// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use nix::unistd::{AccessFlags, access};

use crate::descriptor::HarnessDescriptor;

const DEFAULT_PATH: &str = "/usr/bin:/bin";

#[must_use]
pub fn resolve_harness_program(env_var: &str, default_program: &'static str) -> OsString {
    std::env::var_os(env_var)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| OsString::from(default_program))
}

#[must_use]
pub fn is_descriptor_available(descriptor: &HarnessDescriptor) -> bool {
    let program = resolve_harness_program(descriptor.binary_env_var, descriptor.binary_name);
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

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    meta.is_file() && access(path, AccessFlags::X_OK).is_ok()
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::ffi::OsStr;
    use std::fmt;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    use uuid::Uuid;

    use super::{is_executable_available, is_executable_available_in};

    #[derive(Debug)]
    enum ProcessTestError {
        Io(std::io::Error),
        JoinPaths(std::env::JoinPathsError),
    }

    impl fmt::Display for ProcessTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::JoinPaths(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for ProcessTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::JoinPaths(err) => Some(err),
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
}
