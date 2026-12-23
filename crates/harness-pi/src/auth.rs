// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};

use beamshift_harness::{
    HarnessAuthCheckTarget, HarnessAuthSpec, HarnessAuthStatus, owned_login_args,
    run_auth_check_command,
};
use serde::Deserialize;

pub(crate) const PI_AUTH_SPEC: HarnessAuthSpec = HarnessAuthSpec {
    flake_attr: "harness-pi",
    login_args: &["auth", "login"],
};

#[derive(Deserialize)]
struct PiAuthCheckOutput {
    status: String,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

fn non_empty_trimmed(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn pi_list_models_has_any_model(stdout: &str) -> bool {
    if stdout.to_ascii_lowercase().contains("no models available") {
        return false;
    }
    let non_empty_lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if non_empty_lines.is_empty() {
        return false;
    }
    if non_empty_lines.len() == 1 {
        let mut columns = non_empty_lines[0].split_whitespace();
        let is_header = columns
            .next()
            .is_some_and(|first| first.eq_ignore_ascii_case("provider"))
            && columns
                .next()
                .is_some_and(|second| second.eq_ignore_ascii_case("model"));
        return !is_header;
    }
    true
}

pub(crate) fn pi_login_args_for(provider: Option<&str>) -> Vec<String> {
    match provider.and_then(non_empty_trimmed) {
        Some(provider_name) => vec![
            String::from("auth"),
            String::from("login"),
            provider_name.to_owned(),
        ],
        None => Vec::new(),
    }
}

pub(crate) async fn check_pi_auth(
    program: &OsStr,
    prefix_args: &[OsString],
    target: HarnessAuthCheckTarget<'_>,
) -> HarnessAuthStatus {
    let provider = target.provider.and_then(non_empty_trimmed);
    let model = target.model.and_then(non_empty_trimmed);

    if provider.is_some() || model.is_some() {
        let mut args = vec!["auth", "check"];
        if let Some(provider_name) = provider {
            args.push("--provider");
            args.push(provider_name);
        }
        if let Some(model_name) = model {
            args.push("--model");
            args.push(model_name);
        }
        args.push("--json");
        args.push("--no-refresh");

        let output = match run_auth_check_command(program, prefix_args, &args).await {
            Ok(output) => output,
            Err(err) => {
                return HarnessAuthStatus::Unknown {
                    reason: format!("Failed to run Pi auth check: {err}"),
                };
            }
        };
        let Ok(parsed) = serde_json::from_str::<PiAuthCheckOutput>(output.stdout.trim()) else {
            return HarnessAuthStatus::Unknown {
                reason: format!("Could not parse Pi auth check output ({}).", output.status),
            };
        };
        match parsed.status.as_str() {
            "ready" => HarnessAuthStatus::Authenticated,
            "not_ready" | "invalid" => {
                let resolved_provider = parsed
                    .provider
                    .as_deref()
                    .and_then(non_empty_trimmed)
                    .or(provider)
                    .map(str::to_owned);
                let login_args = match resolved_provider.as_deref() {
                    Some(provider_name) => vec![
                        String::from("auth"),
                        String::from("login"),
                        provider_name.to_owned(),
                    ],
                    None => owned_login_args(PI_AUTH_SPEC.login_args),
                };
                let detail = parsed
                    .reason
                    .as_deref()
                    .and_then(non_empty_trimmed)
                    .map_or_else(
                        || String::from("Pi provider authentication is required."),
                        str::to_owned,
                    );
                HarnessAuthStatus::Unauthenticated {
                    detail,
                    provider: resolved_provider,
                    login_args,
                }
            }
            other => HarnessAuthStatus::Unknown {
                reason: format!("Unrecognized Pi auth status '{other}'."),
            },
        }
    } else {
        let output = match run_auth_check_command(program, prefix_args, &["--list-models"]).await {
            Ok(output) => output,
            Err(err) => {
                return HarnessAuthStatus::Unknown {
                    reason: format!("Failed to run Pi model check: {err}"),
                };
            }
        };
        if !output.status.success() {
            return HarnessAuthStatus::Unknown {
                reason: format!("Pi model check exited unexpectedly ({}).", output.status),
            };
        }
        if pi_list_models_has_any_model(&output.stdout) {
            HarnessAuthStatus::Authenticated
        } else {
            HarnessAuthStatus::Unauthenticated {
                detail: String::from(
                    "No authenticated models are available in Pi. Launch Pi on the host and run /login.",
                ),
                provider: None,
                login_args: Vec::new(),
            }
        }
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

    use crate::PiDriver;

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
    async fn pi_auth_check_handles_targeted_provider_and_model_json_states() -> Result<(), io::Error>
    {
        let dir = TempDirGuard::new("beamshift-pi-auth-targeted")?;
        let driver = PiDriver;

        let spec = driver.auth_spec();
        assert!(spec.is_some());
        if let Some(spec) = spec {
            assert_eq!(spec.flake_attr, "harness-pi");
            assert_eq!(spec.login_args, &["auth", "login"]);
        }

        let ready_script = write_script(
            &dir.path,
            "ready.sh",
            "#!/bin/sh\nif [ \"$*\" = \"--wrap auth check --provider anthropic --model anthropic/claude-sonnet-4-5 --json --no-refresh\" ]; then printf '{\"status\":\"ready\",\"provider\":\"anthropic\"}\\n'; exit 0; fi\nexit 9\n",
        )?;
        let status = driver
            .check_auth_with_command(
                ready_script.as_os_str(),
                &[OsString::from("--wrap")],
                HarnessAuthCheckTarget {
                    provider: Some("anthropic"),
                    model: Some("anthropic/claude-sonnet-4-5"),
                },
            )
            .await;
        assert_eq!(status, HarnessAuthStatus::Authenticated);

        let not_ready_script = write_script(
            &dir.path,
            "not-ready.sh",
            "#!/bin/sh\nprintf '{\"status\":\"not_ready\",\"provider\":\"openai\",\"reason\":\"No API key or OAuth session\"}\\n'\nexit 1\n",
        )?;
        let status = driver
            .check_auth_with_command(
                not_ready_script.as_os_str(),
                &[],
                HarnessAuthCheckTarget {
                    provider: None,
                    model: Some("openai/gpt-5"),
                },
            )
            .await;
        assert_eq!(
            status,
            HarnessAuthStatus::Unauthenticated {
                detail: String::from("No API key or OAuth session"),
                provider: Some(String::from("openai")),
                login_args: vec![
                    String::from("auth"),
                    String::from("login"),
                    String::from("openai"),
                ],
            }
        );

        let invalid_no_provider = write_script(
            &dir.path,
            "invalid.sh",
            "#!/bin/sh\nprintf '{\"status\":\"invalid\"}\\n'\nexit 1\n",
        )?;
        let status = driver
            .check_auth_with_command(
                invalid_no_provider.as_os_str(),
                &[],
                HarnessAuthCheckTarget {
                    provider: None,
                    model: Some("custom-model"),
                },
            )
            .await;
        assert_eq!(
            status,
            HarnessAuthStatus::Unauthenticated {
                detail: String::from("Pi provider authentication is required."),
                provider: None,
                login_args: vec![String::from("auth"), String::from("login")],
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn pi_auth_check_returns_unknown_for_unrecognized_status_or_bad_json()
    -> Result<(), io::Error> {
        let dir = TempDirGuard::new("beamshift-pi-auth-unknown")?;
        let driver = PiDriver;

        let other_status = write_script(
            &dir.path,
            "other.sh",
            "#!/bin/sh\nprintf '{\"status\":\"mystery\"}\\n'\nexit 0\n",
        )?;
        let status = driver
            .check_auth_with_command(
                other_status.as_os_str(),
                &[],
                HarnessAuthCheckTarget {
                    provider: Some("anthropic"),
                    model: None,
                },
            )
            .await;
        assert!(matches!(status, HarnessAuthStatus::Unknown { .. }));

        let bad_json = write_script(&dir.path, "bad.sh", "#!/bin/sh\nprintf 'oops'\nexit 0\n")?;
        let status = driver
            .check_auth_with_command(
                bad_json.as_os_str(),
                &[],
                HarnessAuthCheckTarget {
                    provider: Some("anthropic"),
                    model: None,
                },
            )
            .await;
        assert!(matches!(status, HarnessAuthStatus::Unknown { .. }));
        Ok(())
    }

    #[tokio::test]
    async fn pi_auth_check_handles_untargeted_list_models_states() -> Result<(), io::Error> {
        let dir = TempDirGuard::new("beamshift-pi-auth-list")?;
        let driver = PiDriver;

        let with_models = write_script(
            &dir.path,
            "models.sh",
            "#!/bin/sh\nif [ \"$1\" = \"--list-models\" ]; then printf 'provider model context\\nanthropic claude-sonnet-4-5 200k\\n'; exit 0; fi\nexit 9\n",
        )?;
        let status = driver
            .check_auth_with_command(
                with_models.as_os_str(),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert_eq!(status, HarnessAuthStatus::Authenticated);

        let no_models = write_script(
            &dir.path,
            "no-models.sh",
            "#!/bin/sh\nprintf 'No models available. Set an API key or run /login.\\n'\nexit 0\n",
        )?;
        let status = driver
            .check_auth_with_command(
                no_models.as_os_str(),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert!(matches!(
            status,
            HarnessAuthStatus::Unauthenticated {
                provider: None,
                ref login_args,
                ..
            } if login_args.is_empty()
        ));

        let header_only = write_script(
            &dir.path,
            "header.sh",
            "#!/bin/sh\nprintf 'provider model context\\n'\nexit 0\n",
        )?;
        let status = driver
            .check_auth_with_command(
                header_only.as_os_str(),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert!(matches!(
            status,
            HarnessAuthStatus::Unauthenticated {
                provider: None,
                ref login_args,
                ..
            } if login_args.is_empty()
        ));

        let failed = write_script(&dir.path, "fail.sh", "#!/bin/sh\nexit 2\n")?;
        let status = driver
            .check_auth_with_command(failed.as_os_str(), &[], HarnessAuthCheckTarget::default())
            .await;
        assert!(matches!(status, HarnessAuthStatus::Unknown { .. }));

        let missing = driver
            .check_auth_with_command(
                OsStr::new("/nonexistent/beamshift-pi-auth"),
                &[],
                HarnessAuthCheckTarget::default(),
            )
            .await;
        assert!(matches!(missing, HarnessAuthStatus::Unknown { .. }));
        Ok(())
    }
}
