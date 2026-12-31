// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsString;
use std::path::PathBuf;

use beamshift_contracts::{
    HarnessAuthCheckResponse, HarnessAuthRequiredDetails, HarnessAuthStateWire, HarnessId,
};
use beamshift_core::manager_catalog::CatalogModel;
use beamshift_harness::{HarnessAuthCheckTarget, HarnessAuthSpec, HarnessAuthStatus};
use beamshift_isolated_vm::VmToolchain;
use tracing::warn;

use crate::api::ApiError;
use crate::harness_policy::HarnessPolicy;

pub const DEFAULT_BEAMSHIFT_FLAKE: &str = "github:xdevs23/beamshift";
const MAX_PROVIDER_LEN: usize = 128;
const MAX_MODEL_LEN: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessAuthCheckOutcome {
    NotRequired,
    Authenticated,
    Unauthenticated(HarnessAuthRequiredDetails),
    Unknown { reason: String },
}

#[must_use]
pub fn shell_quote_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg.starts_with('#')
        && arg.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'-' | b'_' | b'.' | b'/' | b':' | b'#' | b'@' | b'+' | b'=' | b','
                )
        })
    {
        return arg.to_owned();
    }
    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn configured_flake_ref(toolchain: &VmToolchain) -> Option<&str> {
    toolchain
        .agentic_vm_flake
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostLoginCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

fn format_env_prefix(auth_env: &[(&str, &str)]) -> String {
    let mut prefix = String::new();
    for (key, value) in auth_env {
        prefix.push_str(key);
        prefix.push('=');
        prefix.push_str(&shell_quote_arg(value));
        prefix.push(' ');
    }
    prefix
}

#[must_use]
pub fn format_nix_login_command(
    spec: HarnessAuthSpec,
    toolchain: &VmToolchain,
    login_args: &[String],
) -> String {
    let env_prefix = format_env_prefix(spec.auth_env);
    let flake_ref = configured_flake_ref(toolchain).unwrap_or(DEFAULT_BEAMSHIFT_FLAKE);
    let installable = format!("{flake_ref}#{}", spec.flake_attr);
    if login_args.is_empty() {
        format!("{env_prefix}nix run {}", shell_quote_arg(&installable))
    } else {
        let args = login_args
            .iter()
            .map(|arg| shell_quote_arg(arg))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "{env_prefix}nix run {} -- {args}",
            shell_quote_arg(&installable)
        )
    }
}

#[must_use]
pub fn format_nix_login_command_template(spec: HarnessAuthSpec, toolchain: &VmToolchain) -> String {
    let env_prefix = format_env_prefix(spec.auth_env);
    let flake_ref = configured_flake_ref(toolchain).unwrap_or(DEFAULT_BEAMSHIFT_FLAKE);
    let installable = format!("{flake_ref}#{}", spec.flake_attr);
    if spec.login_args.is_empty() {
        format!(
            "{env_prefix}nix run {} -- <provider>",
            shell_quote_arg(&installable)
        )
    } else {
        let args = spec
            .login_args
            .iter()
            .map(|arg| shell_quote_arg(arg))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "{env_prefix}nix run {} -- {args} <provider>",
            shell_quote_arg(&installable)
        )
    }
}

fn validate_non_flag_arg(
    raw: Option<&str>,
    max_len: usize,
    code: &'static str,
    message: &'static str,
) -> Result<Option<String>, ApiError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.chars().any(char::is_control) {
        return Err(ApiError::bad_request(code, message));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > max_len || trimmed.starts_with('-') {
        return Err(ApiError::bad_request(code, message));
    }
    Ok(Some(trimmed.to_owned()))
}

pub fn validate_login_provider(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    validate_non_flag_arg(
        raw,
        MAX_PROVIDER_LEN,
        "invalid_provider",
        "Provider name is invalid.",
    )
}

pub fn validate_check_model(raw: Option<&str>) -> Result<Option<String>, ApiError> {
    validate_non_flag_arg(
        raw,
        MAX_MODEL_LEN,
        "invalid_model",
        "Model name is invalid.",
    )
}

pub fn build_host_login_command(
    harnesses: &HarnessPolicy,
    toolchain: &VmToolchain,
    harness: &HarnessId,
    provider: Option<&str>,
) -> Result<HostLoginCommand, ApiError> {
    let Some(spec) = harnesses.auth_spec(harness) else {
        return Err(ApiError::bad_request(
            "harness_auth_unsupported",
            format!(
                "{} does not support host sign-in.",
                harnesses.display_name(harness)
            ),
        ));
    };
    let Some(login_args) = harnesses.login_args_for(harness, provider) else {
        if spec.requires_provider_for_login {
            return Err(ApiError::bad_request(
                "provider_required",
                format!(
                    "Select a provider to sign in to {}.",
                    harnesses.display_name(harness)
                ),
            ));
        }
        return Err(ApiError::bad_request(
            "harness_auth_unsupported",
            format!(
                "{} does not support host sign-in.",
                harnesses.display_name(harness)
            ),
        ));
    };
    let env: Vec<(String, String)> = spec
        .auth_env
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    if let Some(flake_ref) = configured_flake_ref(toolchain) {
        let mut args = vec![
            String::from("run"),
            format!("{flake_ref}#{}", spec.flake_attr),
        ];
        if !login_args.is_empty() {
            args.push(String::from("--"));
            args.extend(login_args);
        }
        return Ok(HostLoginCommand {
            program: toolchain.nix_bin.clone(),
            args,
            env,
        });
    }
    if harnesses.is_available_on_host(harness)
        && let Some(program) = harnesses.resolve_program(harness)
    {
        return Ok(HostLoginCommand {
            program: PathBuf::from(program),
            args: login_args,
            env,
        });
    }
    let mut args = vec![
        String::from("run"),
        format!("{DEFAULT_BEAMSHIFT_FLAKE}#{}", spec.flake_attr),
    ];
    if !login_args.is_empty() {
        args.push(String::from("--"));
        args.extend(login_args);
    }
    Ok(HostLoginCommand {
        program: toolchain.nix_bin.clone(),
        args,
        env,
    })
}

#[must_use]
pub fn resolve_model_provider<'a>(
    models: &'a [CatalogModel],
    harness: &HarnessId,
    model: &'a str,
) -> Option<&'a str> {
    if let Some(found) = models
        .iter()
        .find(|entry| entry.harness == *harness && entry.id == model)
        .and_then(|entry| entry.provider.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Some(found);
    }
    model
        .split_once('/')
        .map(|(prefix, _)| prefix.trim())
        .filter(|value| !value.is_empty())
}

pub async fn check_harness_auth(
    harnesses: &HarnessPolicy,
    toolchain: &VmToolchain,
    harness: &HarnessId,
    target: HarnessAuthCheckTarget<'_>,
    can_run_host_login: bool,
) -> HarnessAuthCheckOutcome {
    let Some(spec) = harnesses.auth_spec(harness) else {
        return HarnessAuthCheckOutcome::NotRequired;
    };
    let (program, prefix_args) = if harnesses.is_available_on_host(harness)
        && let Some(program) = harnesses.resolve_program(harness)
    {
        (program, Vec::new())
    } else if let Some(flake_ref) = configured_flake_ref(toolchain) {
        let program = toolchain.nix_bin.as_os_str().to_os_string();
        let prefix_args = vec![
            OsString::from("run"),
            OsString::from(format!("{flake_ref}#{}", spec.flake_attr)),
            OsString::from("--"),
        ];
        (program, prefix_args)
    } else {
        return HarnessAuthCheckOutcome::Unknown {
            reason: String::from(
                "Neither the harness binary nor a Nix flake is configured on the host.",
            ),
        };
    };

    match harnesses
        .check_auth_with_command(harness, &program, &prefix_args, target)
        .await
    {
        HarnessAuthStatus::Authenticated => HarnessAuthCheckOutcome::Authenticated,
        HarnessAuthStatus::Unauthenticated {
            detail,
            provider,
            login_args,
        } => {
            let requires_provider = spec.requires_provider_for_login;
            let login_command = match login_args.as_deref() {
                Some(args) => Some(format_nix_login_command(spec, toolchain, args)),
                None if requires_provider => {
                    Some(format_nix_login_command_template(spec, toolchain))
                }
                None => None,
            };
            HarnessAuthCheckOutcome::Unauthenticated(HarnessAuthRequiredDetails {
                harness: harness.clone(),
                display_name: harnesses.display_name(harness).to_owned(),
                provider,
                detail: (!detail.trim().is_empty()).then_some(detail),
                login_command,
                can_run_host_login,
                requires_provider,
            })
        }
        HarnessAuthStatus::Unknown { reason } => HarnessAuthCheckOutcome::Unknown { reason },
    }
}

#[must_use]
pub fn auth_required_message(details: &HarnessAuthRequiredDetails) -> String {
    let subject = match details.provider.as_deref() {
        Some(provider) => format!("{} ({provider})", details.display_name),
        None => details.display_name.clone(),
    };
    match details.login_command.as_deref() {
        Some(cmd) => format!(
            "{subject} is not signed in. Sign in on the host before launching the VM: {cmd}"
        ),
        None => format!("{subject} is not signed in. Sign in on the host before launching the VM."),
    }
}

pub async fn ensure_harness_authenticated_for_api(
    harnesses: &HarnessPolicy,
    toolchain: &VmToolchain,
    harness: &HarnessId,
    target: HarnessAuthCheckTarget<'_>,
    can_run_host_login: bool,
) -> Result<(), ApiError> {
    match check_harness_auth(harnesses, toolchain, harness, target, can_run_host_login).await {
        HarnessAuthCheckOutcome::Authenticated | HarnessAuthCheckOutcome::NotRequired => Ok(()),
        HarnessAuthCheckOutcome::Unauthenticated(details) => {
            let message = auth_required_message(&details);
            Err(ApiError::harness_auth_required(message, details))
        }
        HarnessAuthCheckOutcome::Unknown { reason } => {
            warn!(
                harness = %harness,
                %reason,
                "could not verify harness authentication before VM launch; proceeding"
            );
            Ok(())
        }
    }
}

#[must_use]
pub fn outcome_to_check_response(
    harnesses: &HarnessPolicy,
    toolchain: &VmToolchain,
    harness: &HarnessId,
    provider_hint: Option<&str>,
    can_run_host_login: bool,
    outcome: HarnessAuthCheckOutcome,
) -> HarnessAuthCheckResponse {
    let display_name = harnesses.display_name(harness).to_owned();
    let auth_spec = harnesses.auth_spec(harness);
    let requires_provider = auth_spec.is_some_and(|spec| spec.requires_provider_for_login);
    let default_login_command = auth_spec.and_then(|spec| {
        if let Some(login_args) = harnesses.login_args_for(harness, provider_hint) {
            Some(format_nix_login_command(spec, toolchain, &login_args))
        } else if spec.requires_provider_for_login {
            Some(format_nix_login_command_template(spec, toolchain))
        } else {
            None
        }
    });
    match outcome {
        HarnessAuthCheckOutcome::NotRequired => HarnessAuthCheckResponse {
            harness: harness.clone(),
            display_name,
            state: HarnessAuthStateWire::NotRequired,
            provider: provider_hint.map(str::to_owned),
            detail: None,
            login_command: None,
            can_run_host_login: false,
            requires_provider: false,
        },
        HarnessAuthCheckOutcome::Authenticated => HarnessAuthCheckResponse {
            harness: harness.clone(),
            display_name,
            state: HarnessAuthStateWire::Authenticated,
            provider: provider_hint.map(str::to_owned),
            detail: None,
            login_command: default_login_command,
            can_run_host_login,
            requires_provider,
        },
        HarnessAuthCheckOutcome::Unauthenticated(details) => HarnessAuthCheckResponse {
            harness: details.harness,
            display_name: details.display_name,
            state: HarnessAuthStateWire::Unauthenticated,
            provider: details.provider,
            detail: details.detail,
            login_command: details.login_command,
            can_run_host_login: details.can_run_host_login,
            requires_provider: details.requires_provider,
        },
        HarnessAuthCheckOutcome::Unknown { reason } => HarnessAuthCheckResponse {
            harness: harness.clone(),
            display_name,
            state: HarnessAuthStateWire::Unknown,
            provider: provider_hint.map(str::to_owned),
            detail: Some(reason),
            login_command: default_login_command,
            can_run_host_login,
            requires_provider,
        },
    }
}

#[cfg(test)]
mod tests {
    use beamshift_harness::HarnessAuthSpec;
    use beamshift_isolated_vm::VmToolchain;

    use super::{
        DEFAULT_BEAMSHIFT_FLAKE, format_nix_login_command, format_nix_login_command_template,
        shell_quote_arg, validate_check_model, validate_login_provider,
    };

    #[test]
    fn format_nix_login_command_quotes_paths_and_uses_default_flake_fallback() {
        let spec = HarnessAuthSpec {
            flake_attr: "harness-cc",
            login_args: &["auth", "login"],
            requires_provider_for_login: false,
            auth_env: &[],
        };
        let default_tc = VmToolchain::with_default_nix();
        let cmd = format_nix_login_command(
            spec,
            &default_tc,
            &[String::from("auth"), String::from("login")],
        );
        assert_eq!(
            cmd,
            format!("nix run {DEFAULT_BEAMSHIFT_FLAKE}#harness-cc -- auth login")
        );

        let spaced_tc = VmToolchain {
            agentic_vm_flake: Some(String::from("/my projects/beamshift")),
            ..VmToolchain::with_default_nix()
        };
        let cmd = format_nix_login_command(spec, &spaced_tc, &[]);
        assert_eq!(cmd, "nix run '/my projects/beamshift#harness-cc'");
        assert_eq!(shell_quote_arg("a'b"), "'a'\\''b'");

        let pi_spec = HarnessAuthSpec {
            flake_attr: "harness-pi",
            login_args: &["auth", "login"],
            requires_provider_for_login: true,
            auth_env: &[],
        };
        assert_eq!(
            format_nix_login_command_template(pi_spec, &default_tc),
            format!("nix run {DEFAULT_BEAMSHIFT_FLAKE}#harness-pi -- auth login <provider>")
        );
        assert_eq!(
            format_nix_login_command(
                pi_spec,
                &default_tc,
                &[
                    String::from("auth"),
                    String::from("login"),
                    String::from("my gw"),
                ],
            ),
            format!("nix run {DEFAULT_BEAMSHIFT_FLAKE}#harness-pi -- auth login 'my gw'")
        );

        let agy_spec = HarnessAuthSpec {
            flake_attr: "harness-agy",
            login_args: &["login"],
            requires_provider_for_login: false,
            auth_env: &[("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")],
        };
        assert_eq!(
            format_nix_login_command(agy_spec, &default_tc, &[String::from("login")]),
            format!(
                "AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 nix run {DEFAULT_BEAMSHIFT_FLAKE}#harness-agy -- login"
            )
        );
        assert_eq!(
            format_nix_login_command_template(agy_spec, &default_tc),
            format!(
                "AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 nix run {DEFAULT_BEAMSHIFT_FLAKE}#harness-agy -- login <provider>"
            )
        );

        let quoted_env_spec = HarnessAuthSpec {
            flake_attr: "harness-agy",
            login_args: &["login"],
            requires_provider_for_login: false,
            auth_env: &[
                ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1"),
                ("CUSTOM_VALUE", "has space"),
            ],
        };
        assert_eq!(
            format_nix_login_command(quoted_env_spec, &default_tc, &[String::from("login")]),
            format!(
                "AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 CUSTOM_VALUE='has space' nix run {DEFAULT_BEAMSHIFT_FLAKE}#harness-agy -- login"
            )
        );
    }

    #[test]
    fn validate_login_provider_and_model_allow_custom_names_and_reject_flags_or_controls() {
        assert_eq!(
            validate_login_provider(Some(" anthropic ")).ok(),
            Some(Some(String::from("anthropic")))
        );
        assert_eq!(
            validate_login_provider(Some("my gw")).ok(),
            Some(Some(String::from("my gw")))
        );
        assert_eq!(
            validate_login_provider(Some("custom/gw")).ok(),
            Some(Some(String::from("custom/gw")))
        );
        assert_eq!(validate_login_provider(Some("  ")).ok(), Some(None));
        assert!(validate_login_provider(Some("--help")).is_err());
        assert!(validate_login_provider(Some("-p")).is_err());
        assert!(validate_login_provider(Some("openai\nwhoami")).is_err());
        assert!(validate_login_provider(Some("openai\0bad")).is_err());
        assert!(validate_login_provider(Some(&"a".repeat(129))).is_err());

        assert_eq!(
            validate_check_model(Some("anthropic/claude-sonnet-4-5")).ok(),
            Some(Some(String::from("anthropic/claude-sonnet-4-5")))
        );
        assert!(validate_check_model(Some("--json")).is_err());
        assert!(validate_check_model(Some("model\r\n")).is_err());
    }
}
