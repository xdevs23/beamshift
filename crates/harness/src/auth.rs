// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};
use std::io;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::process::Command;

const ETXTBSY_MAX_ATTEMPTS: usize = 5;
const ETXTBSY_RETRY_DELAY: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessAuthSpec {
    pub flake_attr: &'static str,
    pub login_args: &'static [&'static str],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HarnessAuthCheckTarget<'a> {
    pub provider: Option<&'a str>,
    pub model: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessAuthStatus {
    Authenticated,
    Unauthenticated {
        detail: String,
        provider: Option<String>,
        login_args: Vec<String>,
    },
    Unknown {
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct AuthCommandOutput {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

#[must_use]
pub fn owned_login_args(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

pub async fn run_auth_check_command(
    program: &OsStr,
    prefix_args: &[OsString],
    check_args: &[&str],
) -> Result<AuthCommandOutput, io::Error> {
    let mut attempt = 0usize;
    let output = loop {
        let mut command = Command::new(program);
        match command
            .args(prefix_args)
            .args(check_args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output()
            .await
        {
            Ok(output) => break output,
            Err(err)
                if err.kind() == io::ErrorKind::ExecutableFileBusy
                    && attempt + 1 < ETXTBSY_MAX_ATTEMPTS =>
            {
                attempt += 1;
                tokio::time::sleep(ETXTBSY_RETRY_DELAY).await;
            }
            Err(err) => return Err(err),
        }
    };
    Ok(AuthCommandOutput {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use uuid::Uuid;

    use super::{owned_login_args, run_auth_check_command};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    #[tokio::test]
    async fn run_auth_check_command_forwards_prefix_and_check_args_with_null_stdin()
    -> Result<(), io::Error> {
        let dir = TempDirGuard::new("beamshift-auth-cmd")?;
        let script = dir.path.join("probe.sh");
        fs::write(
            &script,
            b"#!/bin/sh\nprintf 'args:%s\\n' \"$*\"\nprintf 'err-note\\n' >&2\nif [ -t 0 ]; then exit 9; fi\nexit 0\n",
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;

        let prefix = vec![OsString::from("--prefix"), OsString::from("one")];
        let output =
            run_auth_check_command(script.as_os_str(), &prefix, &["auth", "status"]).await?;
        assert!(output.status.success());
        assert_eq!(output.stdout.trim(), "args:--prefix one auth status");
        assert_eq!(output.stderr.trim(), "err-note");
        assert_eq!(
            owned_login_args(&["auth", "login"]),
            vec![String::from("auth"), String::from("login")]
        );
        Ok(())
    }

    #[tokio::test]
    async fn run_auth_check_command_reports_spawn_error_for_missing_binary() {
        let result = run_auth_check_command(
            OsStr::new("/nonexistent/beamshift-missing-auth-probe"),
            &[],
            &["status"],
        )
        .await;
        assert!(result.is_err());
    }
}
