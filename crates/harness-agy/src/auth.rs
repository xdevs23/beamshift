// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};

use beamshift_harness::{
    HarnessAuthSpec, HarnessAuthStatus, owned_login_args, run_auth_check_command,
};

pub(crate) const AGY_AUTH_SPEC: HarnessAuthSpec = HarnessAuthSpec {
    flake_attr: "harness-agy",
    login_args: &["login"],
};

pub(crate) async fn check_agy_auth(program: &OsStr, prefix_args: &[OsString]) -> HarnessAuthStatus {
    match run_auth_check_command(program, prefix_args, &["login", "--status"]).await {
        Ok(output) if output.status.success() => HarnessAuthStatus::Authenticated,
        Ok(output) if output.status.code() == Some(1) => HarnessAuthStatus::Unauthenticated {
            detail: String::from("Antigravity is not signed in."),
            provider: None,
            login_args: owned_login_args(AGY_AUTH_SPEC.login_args),
        },
        Ok(output) => HarnessAuthStatus::Unknown {
            reason: format!(
                "Antigravity auth check exited unexpectedly ({}).",
                output.status
            ),
        },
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
        }

        let ok_script = write_script(
            &dir.path,
            "ok.sh",
            "#!/bin/sh\nif [ \"$1\" = \"--wrap\" ] && [ \"$2\" = \"login\" ] && [ \"$3\" = \"--status\" ]; then exit 0; fi\nexit 9\n",
        )?;
        let status = driver
            .check_auth_with_command(
                ok_script.as_os_str(),
                &[OsString::from("--wrap")],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert_eq!(status, HarnessAuthStatus::Authenticated);

        let unauth_script = write_script(&dir.path, "unauth.sh", "#!/bin/sh\nexit 1\n")?;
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
                login_args: vec![String::from("login")],
            }
        );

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
}
