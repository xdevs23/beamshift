// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};
use std::io;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::process::Command;

const ETXTBSY_MAX_ATTEMPTS: usize = 5;
const ETXTBSY_RETRY_DELAY: Duration = Duration::from_millis(10);
const MAX_OUTPUT_SUMMARY_CHARS: usize = 200;

const AUTH_CHECK_ENV_ALLOWLIST: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PATH",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "SSL_CERT_FILE",
    "NIX_SSL_CERT_FILE",
    "NIX_CONF_DIR",
    "NIX_REMOTE",
    "NIX_PATH",
    "NIX_PROFILES",
    "NIX_USER_CONF_FILES",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessAuthSpec {
    pub flake_attr: &'static str,
    pub login_args: &'static [&'static str],
    pub requires_provider_for_login: bool,
    pub auth_env: &'static [(&'static str, &'static str)],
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
        login_args: Option<Vec<String>>,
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

#[must_use]
pub fn summarize_auth_command_output(output: &AuthCommandOutput) -> Option<String> {
    let line = output
        .stderr
        .lines()
        .chain(output.stdout.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let mut chars = line.chars();
    let snippet: String = chars.by_ref().take(MAX_OUTPUT_SUMMARY_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{snippet}…"))
    } else {
        Some(snippet)
    }
}

fn apply_sanitized_auth_env<F>(command: &mut Command, mut lookup_env: F) -> &mut Command
where
    F: FnMut(&OsStr) -> Option<OsString>,
{
    let mut configured = command.env_clear();
    for key in AUTH_CHECK_ENV_ALLOWLIST {
        if let Some(value) = lookup_env(OsStr::new(key)) {
            configured = configured.env(key, value);
        }
    }
    configured
}

pub async fn run_auth_check_command(
    program: &OsStr,
    prefix_args: &[OsString],
    check_args: &[&str],
) -> Result<AuthCommandOutput, io::Error> {
    run_auth_check_command_with_overrides(program, prefix_args, check_args, &[]).await
}

pub async fn run_auth_check_command_with_overrides(
    program: &OsStr,
    prefix_args: &[OsString],
    check_args: &[&str],
    extra_env: &[(&str, &str)],
) -> Result<AuthCommandOutput, io::Error> {
    run_auth_check_command_with_env(program, prefix_args, check_args, extra_env, |key| {
        std::env::var_os(key)
    })
    .await
}

async fn run_auth_check_command_with_env<F>(
    program: &OsStr,
    prefix_args: &[OsString],
    check_args: &[&str],
    extra_env: &[(&str, &str)],
    mut lookup_env: F,
) -> Result<AuthCommandOutput, io::Error>
where
    F: FnMut(&OsStr) -> Option<OsString>,
{
    let mut attempt = 0usize;
    let output = loop {
        let mut command = Command::new(program);
        match apply_sanitized_auth_env(&mut command, &mut lookup_env)
            .envs(extra_env.iter().copied())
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
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use tokio::process::Command;
    use uuid::Uuid;

    use super::{
        apply_sanitized_auth_env, owned_login_args, run_auth_check_command,
        run_auth_check_command_with_env, run_auth_check_command_with_overrides,
    };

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
    async fn run_auth_check_command_strips_credential_env_vars_and_keeps_allowlisted_vars()
    -> Result<(), io::Error> {
        let dir = TempDirGuard::new("beamshift-auth-env")?;
        let script = dir.path.join("env.sh");
        fs::write(
            &script,
            b"#!/bin/sh\nprintf 'home=%s|anthropic=%s|claude_oauth=%s|openai=%s\\n' \"${HOME:-}\" \"${ANTHROPIC_API_KEY:-}\" \"${CLAUDE_CODE_OAUTH_TOKEN:-}\" \"${OPENAI_API_KEY:-}\"\n",
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;

        let mut simulated_parent = HashMap::<OsString, OsString>::new();
        drop(simulated_parent.insert(OsString::from("HOME"), OsString::from("/tmp/auth-home")));
        if let Some(path) = std::env::var_os("PATH") {
            drop(simulated_parent.insert(OsString::from("PATH"), path));
        }
        drop(simulated_parent.insert(
            OsString::from("ANTHROPIC_API_KEY"),
            OsString::from("sk-ant-leaked"),
        ));
        drop(simulated_parent.insert(
            OsString::from("CLAUDE_CODE_OAUTH_TOKEN"),
            OsString::from("oauth-leaked"),
        ));
        drop(simulated_parent.insert(
            OsString::from("OPENAI_API_KEY"),
            OsString::from("sk-openai-leaked"),
        ));

        let output = run_auth_check_command_with_env(script.as_os_str(), &[], &[], &[], |key| {
            simulated_parent.get(key).cloned()
        })
        .await?;
        assert!(output.status.success());
        assert_eq!(
            output.stdout.trim(),
            "home=/tmp/auth-home|anthropic=|claude_oauth=|openai="
        );

        let mut pre_seeded = Command::new(&script);
        let seeded = pre_seeded
            .env("ANTHROPIC_API_KEY", "sk-preseeded")
            .env("CLAUDE_CODE_OAUTH_TOKEN", "oauth-preseeded")
            .env("OPENAI_API_KEY", "openai-preseeded");
        let direct = apply_sanitized_auth_env(seeded, |key| simulated_parent.get(key).cloned())
            .output()
            .await?;
        assert!(direct.status.success());
        assert_eq!(
            String::from_utf8_lossy(&direct.stdout).trim(),
            "home=/tmp/auth-home|anthropic=|claude_oauth=|openai="
        );
        Ok(())
    }

    #[tokio::test]
    async fn run_auth_check_command_with_overrides_applies_extra_env_after_sanitization()
    -> Result<(), io::Error> {
        let dir = TempDirGuard::new("beamshift-auth-env-override")?;
        let script = dir.path.join("override.sh");
        fs::write(
            &script,
            b"#!/bin/sh\nprintf 'home=%s|anthropic=%s|force_file=%s\\n' \"${HOME:-}\" \"${ANTHROPIC_API_KEY:-}\" \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE:-}\"\n",
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;

        let mut simulated_parent = HashMap::<OsString, OsString>::new();
        drop(simulated_parent.insert(OsString::from("HOME"), OsString::from("/tmp/auth-home")));
        if let Some(path) = std::env::var_os("PATH") {
            drop(simulated_parent.insert(OsString::from("PATH"), path));
        }
        drop(simulated_parent.insert(
            OsString::from("ANTHROPIC_API_KEY"),
            OsString::from("sk-ant-leaked"),
        ));

        let output = run_auth_check_command_with_env(
            script.as_os_str(),
            &[],
            &[],
            &[("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")],
            |key| simulated_parent.get(key).cloned(),
        )
        .await?;
        assert!(output.status.success());
        assert_eq!(
            output.stdout.trim(),
            "home=/tmp/auth-home|anthropic=|force_file=1"
        );

        let direct = run_auth_check_command_with_overrides(
            script.as_os_str(),
            &[],
            &[],
            &[("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")],
        )
        .await?;
        assert!(direct.status.success());
        assert!(direct.stdout.trim().ends_with("|force_file=1"));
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
