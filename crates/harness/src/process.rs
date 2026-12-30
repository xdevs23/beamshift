// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use beamshift_guest_wire::MCP_CONFIG_ENV_VAR;
use nix::unistd::{AccessFlags, access};
use tokio::process::Command;

use crate::descriptor::HarnessDescriptor;
use crate::driver::DriverError;
use crate::manifest::HarnessManifest;

pub const BEAMSHIFT_MCP_CONFIG_ENV_VAR: &str = MCP_CONFIG_ENV_VAR;
pub const BEAMSHIFT_MCP_SERVER_NAME: &str = "beamshift";
const BEAMSHIFT_MCP_PLUGIN_SERVER_NAME: &str = "beamshift_beamshift";
const SCOPED_MCP_SERVER_INFIX: &str = "_scoped_";
const SCOPED_MCP_HASH_HEX_LEN: usize = 16;
const FNV1A_64_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_64_PRIME: u64 = 0x0100_0000_01b3;
pub const BEAMSHIFT_MCP_BINARY_NAME: &str = "beamshift-mcp-stdio";
const DEFAULT_PATH: &str = "/usr/bin:/bin";

#[must_use]
pub fn resolve_harness_program(
    descriptor: &HarnessDescriptor,
    manifest: &HarnessManifest,
) -> OsString {
    manifest
        .binary_for(descriptor)
        .map_or_else(|| OsString::from(descriptor.binary_name), OsString::from)
}

#[must_use]
pub fn is_descriptor_available(descriptor: &HarnessDescriptor, manifest: &HarnessManifest) -> bool {
    let program = resolve_harness_program(descriptor, manifest);
    is_executable_available(&program, None)
}

#[must_use]
pub fn is_executable_available(program: &OsStr, cwd: Option<&Path>) -> bool {
    let path_env = std::env::var_os("PATH");
    is_executable_available_in(program, cwd, path_env.as_deref())
}

fn is_executable_available_in(
    program: &OsStr,
    cwd: Option<&Path>,
    path_env: Option<&OsStr>,
) -> bool {
    if program.is_empty() {
        return false;
    }
    let path = Path::new(program);
    if program.as_bytes().contains(&b'/') {
        let resolved = if path.is_relative()
            && let Some(base) = cwd
        {
            base.join(path)
        } else {
            path.to_path_buf()
        };
        return is_executable_file(&resolved);
    }
    let search_path = path_env.unwrap_or_else(|| OsStr::new(DEFAULT_PATH));
    std::env::split_paths(search_path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| {
            let candidate = if dir.is_relative()
                && let Some(base) = cwd
            {
                base.join(dir).join(path)
            } else {
                dir.join(path)
            };
            is_executable_file(&candidate)
        })
}

#[must_use]
pub fn resolve_mcp_config_path(explicit: Option<&str>, env_var: Option<&str>) -> Option<String> {
    if let Some(path) = explicit.filter(|value| !value.trim().is_empty()) {
        return Some(path.to_owned());
    }
    let env_var = env_var.filter(|value| !value.trim().is_empty())?;
    std::env::var(env_var)
        .ok()
        .filter(|path| !path.trim().is_empty() && Path::new(path).is_file())
}

pub fn validate_beamshift_mcp_config_path(
    beamshift_mcp_config_path: Option<&str>,
) -> Result<Option<&str>, DriverError> {
    match beamshift_mcp_config_path {
        None => Ok(None),
        Some(path) if path.trim().is_empty() => Err(DriverError::InvalidConfiguration {
            message: "beamshift_mcp_config_path must not be blank".to_owned(),
        }),
        Some(path) => Ok(Some(path)),
    }
}

pub fn apply_beamshift_mcp_config_env<'a>(
    command: &'a mut Command,
    beamshift_mcp_config_path: Option<&str>,
) -> Result<&'a mut Command, DriverError> {
    match validate_beamshift_mcp_config_path(beamshift_mcp_config_path)? {
        Some(path) => Ok(command.env(BEAMSHIFT_MCP_CONFIG_ENV_VAR, path)),
        None => Ok(command),
    }
}

pub fn inject_beamshift_mcp_config_env(
    name: &str,
    command: &str,
    env: &mut BTreeMap<String, String>,
    cred_path: &str,
) {
    if is_beamshift_mcp_server_entry(name, command) {
        env.extend([(
            BEAMSHIFT_MCP_CONFIG_ENV_VAR.to_owned(),
            cred_path.to_owned(),
        )]);
    }
}

#[must_use]
pub fn is_beamshift_mcp_server_entry(name: &str, command: &str) -> bool {
    name == BEAMSHIFT_MCP_SERVER_NAME
        || Path::new(command)
            .file_name()
            .and_then(|file| file.to_str())
            == Some(BEAMSHIFT_MCP_BINARY_NAME)
}

#[must_use]
pub fn scoped_beamshift_mcp_server_name(base_name: &str, cred_path: &str) -> String {
    let canonical_base = if base_name == BEAMSHIFT_MCP_PLUGIN_SERVER_NAME {
        BEAMSHIFT_MCP_PLUGIN_SERVER_NAME
    } else {
        BEAMSHIFT_MCP_SERVER_NAME
    };
    let hash = cred_path
        .as_bytes()
        .iter()
        .fold(FNV1A_64_OFFSET_BASIS, |acc, byte| {
            (acc ^ u64::from(*byte)).wrapping_mul(FNV1A_64_PRIME)
        });
    format!("{canonical_base}{SCOPED_MCP_SERVER_INFIX}{hash:016x}")
}

#[must_use]
pub fn is_scoped_beamshift_mcp_server_name(server: &str) -> bool {
    [BEAMSHIFT_MCP_SERVER_NAME, BEAMSHIFT_MCP_PLUGIN_SERVER_NAME]
        .into_iter()
        .any(|base| is_scoped_variant_of(server, base))
}

#[must_use]
pub fn is_beamshift_mcp_server_name(server: &str) -> bool {
    [BEAMSHIFT_MCP_SERVER_NAME, BEAMSHIFT_MCP_PLUGIN_SERVER_NAME]
        .into_iter()
        .any(|base| server == base || is_scoped_variant_of(server, base))
}

fn is_scoped_variant_of(server: &str, base: &str) -> bool {
    server
        .strip_prefix(base)
        .and_then(|rest| rest.strip_prefix(SCOPED_MCP_SERVER_INFIX))
        .is_some_and(|hex| {
            hex.len() == SCOPED_MCP_HASH_HEX_LEN
                && hex
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && access(path, AccessFlags::X_OK).is_ok()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::ffi::{OsStr, OsString};
    use std::fmt;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    use beamshift_contracts::{HarnessId, InvalidHarnessId};
    use uuid::Uuid;

    use crate::descriptor::{
        CancelSessionPolicy, CompactSupport, ForkSupport, HarnessCapabilities, HarnessDescriptor,
        ImagePromptSupport,
    };
    use crate::manifest::{HarnessManifest, HarnessManifestEntry, HarnessManifestError};

    use super::{
        is_beamshift_mcp_server_name, is_executable_available, is_executable_available_in,
        resolve_harness_program, scoped_beamshift_mcp_server_name,
    };

    #[derive(Debug)]
    enum ProcessTestError {
        Io(std::io::Error),
        JoinPaths(std::env::JoinPathsError),
        InvalidId(InvalidHarnessId),
        Manifest(HarnessManifestError),
    }

    impl fmt::Display for ProcessTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::JoinPaths(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
                Self::Manifest(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for ProcessTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::JoinPaths(err) => Some(err),
                Self::InvalidId(err) => Some(err),
                Self::Manifest(err) => Some(err),
            }
        }
    }

    impl From<std::io::Error> for ProcessTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<std::env::JoinPathsError> for ProcessTestError {
        fn from(err: std::env::JoinPathsError) -> Self {
            Self::JoinPaths(err)
        }
    }

    impl From<InvalidHarnessId> for ProcessTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    impl From<HarnessManifestError> for ProcessTestError {
        fn from(err: HarnessManifestError) -> Self {
            Self::Manifest(err)
        }
    }

    struct TempDir {
        path: PathBuf,
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    #[test]
    fn executable_probe_checks_file_type_permissions_and_relative_cwd() -> Result<(), std::io::Error>
    {
        let dir = TempDir {
            path: std::env::temp_dir().join(format!("beamshift-harness-probe-{}", Uuid::new_v4())),
        };
        fs::create_dir_all(&dir.path)?;

        let non_exec = dir.path.join("not-exec");
        fs::write(&non_exec, b"#!/bin/sh\n")?;
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644))?;
        assert!(!is_executable_available(non_exec.as_os_str(), None));

        let exec = dir.path.join("run-me");
        fs::write(&exec, b"#!/bin/sh\n")?;
        fs::set_permissions(&exec, fs::Permissions::from_mode(0o755))?;
        assert!(is_executable_available(exec.as_os_str(), None));
        assert!(is_executable_available(
            OsStr::new("./run-me"),
            Some(&dir.path)
        ));
        assert!(!is_executable_available(
            OsStr::new("./not-exec"),
            Some(&dir.path)
        ));

        let missing = dir.path.join("missing");
        assert!(!is_executable_available(missing.as_os_str(), None));
        assert!(!is_executable_available(OsStr::new(""), None));
        assert!(!is_executable_available(dir.path.as_os_str(), None));
        Ok(())
    }

    #[test]
    fn executable_probe_searches_path_follows_symlinks_and_rejects_directories()
    -> Result<(), ProcessTestError> {
        let dir = TempDir {
            path: std::env::temp_dir().join(format!("beamshift-harness-path-{}", Uuid::new_v4())),
        };
        let first_bin = dir.path.join("first");
        let second_bin = dir.path.join("second");
        let targets = dir.path.join("targets");
        fs::create_dir_all(&first_bin)?;
        fs::create_dir_all(&second_bin)?;
        fs::create_dir_all(&targets)?;

        let dir_named_tool = first_bin.join("tool");
        fs::create_dir_all(&dir_named_tool)?;
        fs::set_permissions(&dir_named_tool, fs::Permissions::from_mode(0o755))?;

        let non_exec_target = targets.join("plain");
        fs::write(&non_exec_target, b"#!/bin/sh\n")?;
        fs::set_permissions(&non_exec_target, fs::Permissions::from_mode(0o644))?;

        let exec_target = targets.join("real-tool");
        fs::write(&exec_target, b"#!/bin/sh\n")?;
        fs::set_permissions(&exec_target, fs::Permissions::from_mode(0o755))?;

        let exec_link = second_bin.join("tool");
        symlink(&exec_target, &exec_link)?;
        let non_exec_link = second_bin.join("plain-link");
        symlink(&non_exec_target, &non_exec_link)?;
        let dir_link = second_bin.join("dir-link");
        symlink(&targets, &dir_link)?;
        let broken_link = second_bin.join("broken-link");
        symlink(targets.join("absent"), &broken_link)?;

        let joined_path = std::env::join_paths([&first_bin, &second_bin])?;

        assert!(is_executable_available_in(
            OsStr::new("tool"),
            None,
            Some(joined_path.as_os_str())
        ));
        assert!(!is_executable_available_in(
            OsStr::new("tool"),
            None,
            Some(first_bin.as_os_str())
        ));
        assert!(!is_executable_available_in(
            OsStr::new("plain-link"),
            None,
            Some(joined_path.as_os_str())
        ));
        assert!(!is_executable_available_in(
            OsStr::new("dir-link"),
            None,
            Some(joined_path.as_os_str())
        ));
        assert!(!is_executable_available_in(
            OsStr::new("broken-link"),
            None,
            Some(joined_path.as_os_str())
        ));
        assert!(!is_executable_available_in(
            OsStr::new("beamshift-nonexistent-probe-binary"),
            None,
            None
        ));
        Ok(())
    }

    #[test]
    fn resolve_harness_program_uses_manifest_binary_or_falls_back_to_descriptor_binary_name()
    -> Result<(), ProcessTestError> {
        const DESC: HarnessDescriptor = HarnessDescriptor {
            id: "demo",
            display_name: "Demo",
            short_label: "DM",
            vendor: None,
            package_name: "demo-pkg",
            binary_name: "demo-cli",
            mcp_config_env_var: None,
            mcp_schema_path_prefix: None,
            terminal_entrypoints: &[],
            accent_css_var: "--brand",
            sort_order: 10,
            capabilities: HarnessCapabilities {
                fork: ForkSupport::Unsupported,
                compact: CompactSupport::Unsupported,
                native_session_resume: false,
                image_prompt_support: ImagePromptSupport::Unsupported,
                loads_guest_vm_prompt_natively: false,
                supports_mid_turn_steer: false,
                cancel_session_policy: CancelSessionPolicy::KeepSession,
            },
        };

        assert_eq!(
            resolve_harness_program(&DESC, &HarnessManifest::default()),
            OsString::from("demo-cli")
        );

        let pkg_manifest = HarnessManifest::new(
            BTreeMap::new(),
            BTreeMap::from([(
                String::from("demo-pkg"),
                HarnessManifestEntry {
                    nonfree: false,
                    binary: Some(String::from("/nix/store/demo/bin/demo-cli")),
                },
            )]),
        )?;
        assert_eq!(
            resolve_harness_program(&DESC, &pkg_manifest),
            OsString::from("/nix/store/demo/bin/demo-cli")
        );

        let demo_id = HarnessId::parse("demo")?;
        let harness_manifest = HarnessManifest::new(
            BTreeMap::from([(
                demo_id,
                HarnessManifestEntry {
                    nonfree: true,
                    binary: Some(String::from("/custom/demo")),
                },
            )]),
            BTreeMap::from([(
                String::from("demo-pkg"),
                HarnessManifestEntry {
                    nonfree: false,
                    binary: Some(String::from("/nix/store/demo/bin/demo-cli")),
                },
            )]),
        )?;
        assert_eq!(
            resolve_harness_program(&DESC, &harness_manifest),
            OsString::from("/custom/demo")
        );
        Ok(())
    }

    #[test]
    fn scoped_beamshift_mcp_server_name_is_deterministic_and_unique() {
        let first = scoped_beamshift_mcp_server_name("beamshift", "/tmp/subagent-1.json");
        let first_again = scoped_beamshift_mcp_server_name("beamshift", "/tmp/subagent-1.json");
        let second = scoped_beamshift_mcp_server_name("beamshift", "/tmp/subagent-2.json");
        let plugin =
            scoped_beamshift_mcp_server_name("beamshift_beamshift", "/tmp/subagent-1.json");

        assert_eq!(first, first_again);
        assert_ne!(first, second);
        assert!(first.starts_with("beamshift_scoped_"));
        assert_eq!(first.len(), "beamshift_scoped_".len() + 16);
        assert!(plugin.starts_with("beamshift_beamshift_scoped_"));
        assert_eq!(plugin.len(), "beamshift_beamshift_scoped_".len() + 16);
        assert!(is_beamshift_mcp_server_name(&first));
        assert!(is_beamshift_mcp_server_name(&second));
        assert!(is_beamshift_mcp_server_name(&plugin));
    }

    #[test]
    fn is_beamshift_mcp_server_name_validates_strictly() {
        assert!(is_beamshift_mcp_server_name("beamshift"));
        assert!(is_beamshift_mcp_server_name("beamshift_beamshift"));
        assert!(is_beamshift_mcp_server_name(
            "beamshift_scoped_0123456789abcdef"
        ));
        assert!(is_beamshift_mcp_server_name(
            "beamshift_beamshift_scoped_fedcba9876543210"
        ));

        for invalid in [
            "",
            "other",
            "beamshift_other",
            "beamshift_scoped_",
            "beamshift_scoped_0123456789abcde",
            "beamshift_scoped_0123456789abcdef0",
            "beamshift_scoped_0123456789ABCDEF",
            "beamshift_scoped_0123456789abcdeg",
            "beamshift_scoped_../etc/passwd0000",
            "beamshift_scoped_0123456789abcdef/sub",
            "beamshift_extra_scoped_0123456789abcdef",
            "xbeamshift",
            " beamshift",
            "beamshift ",
        ] {
            assert!(
                !is_beamshift_mcp_server_name(invalid),
                "unexpectedly accepted {invalid:?}"
            );
        }
    }
}
