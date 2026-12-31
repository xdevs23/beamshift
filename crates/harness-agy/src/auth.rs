// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};

use beamshift_harness::{
    AuthCommandOutput, HarnessAuthSpec, HarnessAuthStatus, owned_login_args,
    summarize_auth_command_output,
};

use crate::command::{AGY_DEFAULT_ENV, run_agy_auth_probe};

pub(crate) const AGY_AUTH_SPEC: HarnessAuthSpec = HarnessAuthSpec {
    flake_attr: "harness-agy",
    login_args: &["login"],
    requires_provider_for_login: false,
    auth_env: AGY_DEFAULT_ENV,
};

fn is_agy_not_signed_in(output: &AuthCommandOutput) -> bool {
    output.stdout.to_ascii_lowercase().contains("not signed in")
        || output.stderr.to_ascii_lowercase().contains("not signed in")
}

fn unknown_agy_exit(output: &AuthCommandOutput) -> HarnessAuthStatus {
    let reason = match summarize_auth_command_output(output) {
        Some(summary) => format!(
            "Antigravity auth check failed ({}): {summary}",
            output.status
        ),
        None => format!(
            "Antigravity auth check exited unexpectedly ({}).",
            output.status
        ),
    };
    HarnessAuthStatus::Unknown { reason }
}

pub(crate) async fn check_agy_auth(program: &OsStr, prefix_args: &[OsString]) -> HarnessAuthStatus {
    match run_agy_auth_probe(program, prefix_args, &["login", "--status"], false).await {
        Ok(output) if output.status.success() => HarnessAuthStatus::Authenticated,
        Ok(output) if output.status.code() == Some(1) && is_agy_not_signed_in(&output) => {
            let keyring_only = matches!(
                run_agy_auth_probe(program, prefix_args, &["login", "--status"], true).await,
                Ok(plain) if plain.status.success()
            );
            let detail = if keyring_only {
                String::from(
                    "Antigravity is only signed in via the host keyring, which microVMs cannot access. Sign in again to save a file-backed token.",
                )
            } else {
                String::from("Antigravity is not signed in.")
            };
            HarnessAuthStatus::Unauthenticated {
                detail,
                provider: None,
                login_args: Some(owned_login_args(AGY_AUTH_SPEC.login_args)),
            }
        }
        Ok(output) => unknown_agy_exit(&output),
        Err(err) => HarnessAuthStatus::Unknown {
            reason: format!("Failed to run Antigravity auth check: {err}"),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    use beamshift_harness::{HarnessAuthCheckTarget, HarnessAuthStatus, HarnessDriver};
    use uuid::Uuid;

    use crate::AgyDriver;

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

    fn write_script(dir: &Path, name: &str, body: &str) -> Result<PathBuf, io::Error> {
        let path = dir.join(name);
        fs::write(&path, body)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(path)
    }

    #[tokio::test]
    async fn agy_auth_check_parses_authenticated_unauthenticated_and_unknown()
    -> Result<(), io::Error> {
        let dir = TempDirGuard::new("beamshift-agy-auth")?;
        let driver = AgyDriver;

        let spec = driver.auth_spec();
        assert!(spec.is_some());
        if let Some(spec) = spec {
            assert_eq!(spec.flake_attr, "harness-agy");
            assert_eq!(spec.login_args, &["login"]);
            assert!(!spec.requires_provider_for_login);
            assert_eq!(spec.auth_env, &[("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")]);
        }

        let ok_script = write_script(
            &dir.path,
            "ok.sh",
            "#!/bin/sh\nif [ \"$1\" = \"--wrap\" ] && [ \"$2\" = \"login\" ] && [ \"$3\" = \"--status\" ] && [ \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE:-}\" = \"1\" ]; then exit 0; fi\nexit 9\n",
        )?;
        let status = driver
            .check_auth_with_command(
                ok_script.as_os_str(),
                &[OsString::from("--wrap")],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert_eq!(status, HarnessAuthStatus::Authenticated);

        let unauth_script = write_script(
            &dir.path,
            "unauth.sh",
            "#!/bin/sh\nprintf 'Not signed in.\\n' >&2\nexit 1\n",
        )?;
        let status = driver
            .check_auth_with_command(
                unauth_script.as_os_str(),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert_eq!(
            status,
            HarnessAuthStatus::Unauthenticated {
                detail: String::from("Antigravity is not signed in."),
                provider: None,
                login_args: Some(vec![String::from("login")]),
            }
        );

        let bare_exit_one = write_script(&dir.path, "bare1.sh", "#!/bin/sh\nexit 1\n")?;
        let status = driver
            .check_auth_with_command(
                bare_exit_one.as_os_str(),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert!(matches!(status, HarnessAuthStatus::Unknown { .. }));

        let nix_err_script = write_script(
            &dir.path,
            "nix-err.sh",
            "#!/bin/sh\nprintf 'error: unable to download flake\\n' >&2\nexit 1\n",
        )?;
        let status = driver
            .check_auth_with_command(
                nix_err_script.as_os_str(),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert!(matches!(
            status,
            HarnessAuthStatus::Unknown { ref reason }
                if reason.contains("unable to download flake")
        ));

        let err_script = write_script(&dir.path, "err.sh", "#!/bin/sh\nexit 2\n")?;
        let status = driver
            .check_auth_with_command(
                err_script.as_os_str(),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert!(matches!(status, HarnessAuthStatus::Unknown { .. }));

        let missing = driver
            .check_auth_with_command(
                OsStr::new("/nonexistent/beamshift-agy-auth"),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert!(matches!(missing, HarnessAuthStatus::Unknown { .. }));
        Ok(())
    }

    #[tokio::test]
    async fn agy_auth_check_detects_keyring_only_sign_in() -> Result<(), io::Error> {
        let dir = TempDirGuard::new("beamshift-agy-auth-keyring")?;
        let driver = AgyDriver;
        let keyring_only_script = write_script(
            &dir.path,
            "keyring-only.sh",
            "#!/bin/sh\nif [ \"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE:-}\" = \"1\" ]; then printf 'Not signed in.\\n' >&2; exit 1; fi\nexit 0\n",
        )?;
        let status = driver
            .check_auth_with_command(
                keyring_only_script.as_os_str(),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert_eq!(
            status,
            HarnessAuthStatus::Unauthenticated {
                detail: String::from(
                    "Antigravity is only signed in via the host keyring, which microVMs cannot access. Sign in again to save a file-backed token.",
                ),
                provider: None,
                login_args: Some(vec![String::from("login")]),
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn agy_auth_check_detects_keyring_only_sign_in_through_set_default_wrapper()
    -> Result<(), io::Error> {
        let dir = TempDirGuard::new("beamshift-agy-auth-wrapped-keyring")?;
        let driver = AgyDriver;
        let wrapped_keyring_only_script = write_script(
            &dir.path,
            "wrapped-keyring-only.sh",
            "#!/bin/sh\nAGY_CLI_FORCE_FILE_TOKEN_STORAGE=\"${AGY_CLI_FORCE_FILE_TOKEN_STORAGE:-1}\"\nexport AGY_CLI_FORCE_FILE_TOKEN_STORAGE\nif [ \"$AGY_CLI_FORCE_FILE_TOKEN_STORAGE\" = \"1\" ]; then printf 'Not signed in.\\n' >&2; exit 1; fi\nif [ \"$AGY_CLI_FORCE_FILE_TOKEN_STORAGE\" = \"0\" ]; then exit 0; fi\nexit 9\n",
        )?;
        let status = driver
            .check_auth_with_command(
                wrapped_keyring_only_script.as_os_str(),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert_eq!(
            status,
            HarnessAuthStatus::Unauthenticated {
                detail: String::from(
                    "Antigravity is only signed in via the host keyring, which microVMs cannot access. Sign in again to save a file-backed token.",
                ),
                provider: None,
                login_args: Some(vec![String::from("login")]),
            }
        );
        Ok(())
    }
}
