// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};

use beamshift_harness::{
    HarnessAuthCheckTarget, HarnessAuthSpec, HarnessAuthStatus, run_auth_check_command,
};
use serde::Deserialize;

pub(crate) const PI_AUTH_SPEC: HarnessAuthSpec = HarnessAuthSpec {
    flake_attr: "harness-pi",
    login_args: &["auth", "login"],
    requires_provider_for_login: true,
    auth_env: &[],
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

fn is_machine_code(text: &str) -> bool {
    !text.is_empty()
        && !text.chars().any(char::is_whitespace)
        && text
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn format_pi_unauth_detail(raw_reason: Option<&str>, provider: Option<&str>) -> String {
    let reason = raw_reason.and_then(non_empty_trimmed);
    match reason {
        Some("credentials_not_configured" | "missing_credentials" | "no_credentials") => {
            match provider {
                Some(provider_name) => {
                    format!("No credentials are configured for {provider_name}.")
                }
                None => String::from("No credentials are configured for this Pi provider."),
            }
        }
        Some("expired" | "token_expired" | "credentials_expired") => match provider {
            Some(provider_name) => format!("Credentials for {provider_name} have expired."),
            None => String::from("Credentials for this Pi provider have expired."),
        },
        Some("oauth_refresh_required" | "refresh_required") => match provider {
            Some(provider_name) => {
                format!("Credentials for {provider_name} need to be refreshed.")
            }
            None => String::from("Credentials for this Pi provider need to be refreshed."),
        },
        Some("not_authenticated" | "unauthenticated") => match provider {
            Some(provider_name) => format!("Pi is not signed in to {provider_name}."),
            None => String::from("Pi provider authentication is required."),
        },
        Some(other) if !is_machine_code(other) => other.to_owned(),
        Some(_) | None => match provider {
            Some(provider_name) => format!("Pi is not signed in to {provider_name}."),
            None => String::from("Pi provider authentication is required."),
        },
    }
}

fn format_pi_unknown_reason(raw_reason: Option<&str>, provider: Option<&str>) -> String {
    let reason = raw_reason.and_then(non_empty_trimmed);
    match reason {
        Some("provider_not_found") => match provider {
            Some(provider_name) => format!("Pi does not recognize provider '{provider_name}'."),
            None => String::from("Pi did not recognize the requested provider."),
        },
        Some(other) if !is_machine_code(other) => other.to_owned(),
        Some(_) | None => match provider {
            Some(provider_name) => {
                format!("Pi could not verify authentication for {provider_name}.")
            }
            None => String::from("Pi could not verify provider authentication."),
        },
    }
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

pub(crate) fn pi_login_args_for(provider: Option<&str>) -> Option<Vec<String>> {
    provider.and_then(non_empty_trimmed).map(|provider_name| {
        vec![
            String::from("auth"),
            String::from("login"),
            provider_name.to_owned(),
        ]
    })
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
        let resolved_provider = parsed
            .provider
            .as_deref()
            .and_then(non_empty_trimmed)
            .or(provider)
            .map(str::to_owned);
        match parsed.status.as_str() {
            "ready" => HarnessAuthStatus::Authenticated,
            "invalid" => HarnessAuthStatus::Unknown {
                reason: format_pi_unknown_reason(
                    parsed.reason.as_deref(),
                    resolved_provider.as_deref(),
                ),
            },
            "not_ready" => {
                if parsed.reason.as_deref().and_then(non_empty_trimmed)
                    == Some("provider_not_found")
                {
                    return HarnessAuthStatus::Unknown {
                        reason: format_pi_unknown_reason(
                            Some("provider_not_found"),
                            resolved_provider.as_deref(),
                        ),
                    };
                }
                let login_args = pi_login_args_for(resolved_provider.as_deref());
                let detail =
                    format_pi_unauth_detail(parsed.reason.as_deref(), resolved_provider.as_deref());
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
                    "No authenticated models are available in Pi. Sign in to a provider on the host.",
                ),
                provider: None,
                login_args: None,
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

    #[test]
    fn pi_login_args_require_provider_and_preserve_custom_names() {
        let driver = PiDriver;
        assert_eq!(driver.login_args_for(None), None);
        assert_eq!(driver.login_args_for(Some("   ")), None);
        assert_eq!(
            driver.login_args_for(Some("my gw")),
            Some(vec![
                String::from("auth"),
                String::from("login"),
                String::from("my gw"),
            ])
        );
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
            assert!(spec.requires_provider_for_login);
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
            "#!/bin/sh\nprintf '{\"status\":\"not_ready\",\"provider\":\"openai\",\"reason\":\"credentials_not_configured\"}\\n'\nexit 1\n",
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
                detail: String::from("No credentials are configured for openai."),
                provider: Some(String::from("openai")),
                login_args: Some(vec![
                    String::from("auth"),
                    String::from("login"),
                    String::from("openai"),
                ]),
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn pi_auth_check_humanizes_expired_and_machine_code_reasons() -> Result<(), io::Error> {
        let dir = TempDirGuard::new("beamshift-pi-auth-reasons")?;
        let driver = PiDriver;

        let expired_script = write_script(
            &dir.path,
            "expired.sh",
            "#!/bin/sh\nprintf '{\"status\":\"not_ready\",\"provider\":\"anthropic\",\"reason\":\"expired\"}\\n'\nexit 1\n",
        )?;
        let status = driver
            .check_auth_with_command(
                expired_script.as_os_str(),
                &[],
                HarnessAuthCheckTarget {
                    provider: Some("anthropic"),
                    model: None,
                },
            )
            .await;
        assert_eq!(
            status,
            HarnessAuthStatus::Unauthenticated {
                detail: String::from("Credentials for anthropic have expired."),
                provider: Some(String::from("anthropic")),
                login_args: Some(vec![
                    String::from("auth"),
                    String::from("login"),
                    String::from("anthropic"),
                ]),
            }
        );

        let machine_code_fallback = write_script(
            &dir.path,
            "machine.sh",
            "#!/bin/sh\nprintf '{\"status\":\"not_ready\",\"provider\":\"openai\",\"reason\":\"some_future_machine_code\"}\\n'\nexit 1\n",
        )?;
        let status = driver
            .check_auth_with_command(
                machine_code_fallback.as_os_str(),
                &[],
                HarnessAuthCheckTarget {
                    provider: Some("openai"),
                    model: None,
                },
            )
            .await;
        assert_eq!(
            status,
            HarnessAuthStatus::Unauthenticated {
                detail: String::from("Pi is not signed in to openai."),
                provider: Some(String::from("openai")),
                login_args: Some(vec![
                    String::from("auth"),
                    String::from("login"),
                    String::from("openai"),
                ]),
            }
        );
        Ok(())
    }

    #[tokio::test]
    async fn pi_auth_check_maps_invalid_provider_not_found_and_missing_provider()
    -> Result<(), io::Error> {
        let dir = TempDirGuard::new("beamshift-pi-auth-edge")?;
        let driver = PiDriver;

        let provider_not_found = write_script(
            &dir.path,
            "provider-not-found.sh",
            "#!/bin/sh\nprintf '{\"status\":\"not_ready\",\"provider\":\"mystery\",\"reason\":\"provider_not_found\"}\\n'\nexit 1\n",
        )?;
        let status = driver
            .check_auth_with_command(
                provider_not_found.as_os_str(),
                &[],
                HarnessAuthCheckTarget {
                    provider: Some("mystery"),
                    model: None,
                },
            )
            .await;
        assert_eq!(
            status,
            HarnessAuthStatus::Unknown {
                reason: String::from("Pi does not recognize provider 'mystery'."),
            }
        );

        let invalid_status = write_script(
            &dir.path,
            "invalid.sh",
            "#!/bin/sh\nprintf '{\"status\":\"invalid\",\"reason\":\"model_not_found\"}\\n'\nexit 1\n",
        )?;
        let status = driver
            .check_auth_with_command(
                invalid_status.as_os_str(),
                &[],
                HarnessAuthCheckTarget {
                    provider: None,
                    model: Some("custom-model"),
                },
            )
            .await;
        assert_eq!(
            status,
            HarnessAuthStatus::Unknown {
                reason: String::from("Pi could not verify provider authentication."),
            }
        );

        let not_ready_no_provider = write_script(
            &dir.path,
            "no-provider.sh",
            "#!/bin/sh\nprintf '{\"status\":\"not_ready\"}\\n'\nexit 1\n",
        )?;
        let status = driver
            .check_auth_with_command(
                not_ready_no_provider.as_os_str(),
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
                login_args: None,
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
                login_args: None,
                ..
            }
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
                login_args: None,
                ..
            }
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
