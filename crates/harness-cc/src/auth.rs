// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};

use beamshift_harness::{
    HarnessAuthSpec, HarnessAuthStatus, owned_login_args, run_auth_check_command,
};
use serde::Deserialize;

pub(crate) const CC_AUTH_SPEC: HarnessAuthSpec = HarnessAuthSpec {
    flake_attr: "harness-cc",
    login_args: &["auth", "login"],
    requires_provider_for_login: false,
    auth_env: &[],
};

#[derive(Deserialize)]
struct CcAuthStatus {
    #[serde(rename = "loggedIn")]
    logged_in: bool,
}

pub(crate) async fn check_cc_auth(program: &OsStr, prefix_args: &[OsString]) -> HarnessAuthStatus {
    let output =
        match run_auth_check_command(program, prefix_args, &["auth", "status", "--json"]).await {
            Ok(output) => output,
            Err(err) => {
                return HarnessAuthStatus::Unknown {
                    reason: format!("Failed to run Claude Code auth check: {err}"),
                };
            }
        };
    match serde_json::from_str::<CcAuthStatus>(output.stdout.trim()) {
        Ok(parsed) if parsed.logged_in => HarnessAuthStatus::Authenticated,
        Ok(_) => HarnessAuthStatus::Unauthenticated {
            detail: String::from("Claude Code is not signed in."),
            provider: None,
            login_args: Some(owned_login_args(CC_AUTH_SPEC.login_args)),
        },
        Err(_) => HarnessAuthStatus::Unknown {
            reason: format!(
                "Could not parse Claude Code auth status output ({}).",
                output.status
            ),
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

    use crate::CcDriver;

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
    async fn cc_auth_check_parses_authenticated_unauthenticated_and_unknown()
    -> Result<(), io::Error> {
        let dir = TempDirGuard::new("beamshift-cc-auth")?;
        let driver = CcDriver;

        let spec = driver.auth_spec();
        assert!(spec.is_some());
        if let Some(spec) = spec {
            assert_eq!(spec.flake_attr, "harness-cc");
            assert_eq!(spec.login_args, &["auth", "login"]);
        }

        let ok_script = write_script(
            &dir.path,
            "ok.sh",
            "#!/bin/sh\nif [ \"$1\" = \"--wrap\" ] && [ \"$2\" = \"auth\" ] && [ \"$3\" = \"status\" ] && [ \"$4\" = \"--json\" ]; then printf '{\"loggedIn\":true}\\n'; exit 0; fi\nexit 9\n",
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
            "#!/bin/sh\nprintf '{\"loggedIn\":false}\\n'\nexit 1\n",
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
                detail: String::from("Claude Code is not signed in."),
                provider: None,
                login_args: Some(vec![String::from("auth"), String::from("login")]),
            }
        );

        let bad_json = write_script(
            &dir.path,
            "bad.sh",
            "#!/bin/sh\nprintf 'not-json'\nexit 0\n",
        )?;
        let status = driver
            .check_auth_with_command(bad_json.as_os_str(), &[], HarnessAuthCheckTarget::default())
            .await;
        assert!(matches!(status, HarnessAuthStatus::Unknown { .. }));

        let missing = driver
            .check_auth_with_command(
                OsStr::new("/nonexistent/beamshift-cc-auth"),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert!(matches!(missing, HarnessAuthStatus::Unknown { .. }));
        Ok(())
    }
}
