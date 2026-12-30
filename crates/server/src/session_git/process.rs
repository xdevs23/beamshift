// SPDX-License-Identifier: AGPL-3.0-only

use std::path::Path;
use std::process::{Command, ExitStatus};
use std::time::Duration;

use crate::git_hardening::{
    CapturedGitOutput, ConfigInspectTarget, GitExecLimits, GitExecWait, GitOutputBounds,
    HardenedGitExecError, HardeningProfile, MAX_STDERR_BYTES as HARDENING_MAX_STDERR_BYTES,
    NETWORK_GIT_TIMEOUT as HARDENING_NETWORK_TIMEOUT,
    OFFLINE_GIT_TIMEOUT as HARDENING_OFFLINE_TIMEOUT, is_dubious_ownership_stderr,
    run_hardened_git_command, run_hardened_git_command_cancellable,
};
use crate::git_prompt::GitPromptExecContext;

use super::{SessionGitError, SessionGitOperation};

pub(crate) const MAX_STATUS_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_DIFF_BYTES: usize = 512 * 1024;
pub(super) const MAX_SYNC_OUTPUT_BYTES: usize = 512 * 1024;
pub(super) const MAX_STDERR_BYTES: usize = HARDENING_MAX_STDERR_BYTES;
pub(crate) const MAX_SMALL_OUTPUT_BYTES: usize = 64 * 1024;
pub(super) const READONLY_GIT_TIMEOUT: Duration = HARDENING_OFFLINE_TIMEOUT;
pub(super) const NETWORK_GIT_TIMEOUT: Duration = HARDENING_NETWORK_TIMEOUT;
pub(super) const PRODUCTION_ALLOWED_PROTOCOLS: &str = "https:ssh";

const MAX_ERROR_LINES: usize = 8;
const MAX_ERROR_MESSAGE_CHARS: usize = 600;
const READONLY_EXTRA_OVERRIDES: &[(&str, &str)] = &[
    ("core.quotePath", "false"),
    ("color.ui", "false"),
    ("diff.suppressBlankEmpty", "false"),
    ("diff.noprefix", "false"),
];

pub(crate) struct CappedGitOutput {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) status: ExitStatus,
    pub(super) stdout_truncated: bool,
}

impl From<CapturedGitOutput> for CappedGitOutput {
    fn from(captured: CapturedGitOutput) -> Self {
        Self {
            stdout: captured.stdout,
            stderr: captured.stderr,
            status: captured.status,
            stdout_truncated: captured.stdout_truncated,
        }
    }
}

pub(super) fn map_hardened_error(
    operation: SessionGitOperation,
    err: HardenedGitExecError,
) -> SessionGitError {
    match err {
        HardenedGitExecError::UnsafeConfigFile { path } => SessionGitError::GitCommandFailed {
            operation,
            status: None,
            stderr: format!(
                "Git configuration path {} is not a regular file.",
                path.display()
            ),
        },
        HardenedGitExecError::ConfigInspectFailed { status, stderr } => {
            SessionGitError::GitCommandFailed {
                operation: SessionGitOperation::Config,
                status,
                stderr: summarize_git_error_text(&stderr),
            }
        }
        HardenedGitExecError::DubiousOwnership => SessionGitError::DubiousOwnership,
        HardenedGitExecError::OutputTooLarge => SessionGitError::OutputTooLarge { operation },
        HardenedGitExecError::TimedOut { timeout } => {
            SessionGitError::TimedOut { operation, timeout }
        }
        HardenedGitExecError::Cancelled => SessionGitError::Cancelled { operation },
        HardenedGitExecError::Spawn(source) => SessionGitError::SpawnGit { operation, source },
        HardenedGitExecError::ReadOutput(source) => {
            SessionGitError::ReadGitOutput { operation, source }
        }
    }
}

pub(super) fn build_batch_ssh_command(inherited: Option<&str>) -> String {
    let Some(existing) = inherited.map(str::trim).filter(|value| !value.is_empty()) else {
        return String::from("ssh -o BatchMode=yes");
    };
    if has_leading_ssh_executable(existing) {
        let mut parts = existing.splitn(2, char::is_whitespace);
        let binary = parts.next().unwrap_or(existing);
        let rest = parts.next().map_or("", str::trim_start);
        if has_batch_mode_yes_without_no(rest) {
            return existing.to_owned();
        }
        if rest.is_empty() {
            return format!("{binary} -o BatchMode=yes");
        }
        return format!("{binary} -o BatchMode=yes {rest}");
    }
    if has_batch_mode_yes_without_no(existing) {
        return existing.to_owned();
    }
    format!("{existing} -o BatchMode=yes")
}

fn has_leading_ssh_executable(command: &str) -> bool {
    let Some(first) = command.split_whitespace().next() else {
        return false;
    };
    if first.starts_with(['\'', '"']) {
        return false;
    }
    first == "ssh" || first.ends_with("/ssh")
}

fn has_batch_mode_yes_without_no(args: &str) -> bool {
    let lower = args.to_ascii_lowercase();
    lower.contains("batchmode=yes") && !lower.contains("batchmode=no")
}

pub(crate) fn run_git_readonly_raw(
    repo_dir: &Path,
    operation: SessionGitOperation,
    max_stdout_bytes: usize,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CappedGitOutput, SessionGitError> {
    run_hardened_git_command(
        ConfigInspectTarget::WorkTreeDir(repo_dir),
        HardeningProfile::Offline,
        READONLY_EXTRA_OVERRIDES,
        GitExecLimits {
            max_stdout_bytes,
            max_stderr_bytes: MAX_STDERR_BYTES,
            allow_stdout_truncation: false,
            timeout: READONLY_GIT_TIMEOUT,
        },
        move |cmd| configure(cmd.current_dir(repo_dir)),
    )
    .map(CappedGitOutput::from)
    .map_err(|err| map_hardened_error(operation, err))
}

pub(super) fn run_git_readonly_checked(
    repo_dir: &Path,
    operation: SessionGitOperation,
    max_stdout_bytes: usize,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CappedGitOutput, SessionGitError> {
    let output = run_git_readonly_raw(repo_dir, operation, max_stdout_bytes, configure)?;
    if output.status.success() {
        return Ok(output);
    }
    Err(map_failed_git_output(operation, &output))
}

pub(super) fn run_git_readonly_stdout_capped(
    repo_dir: &Path,
    operation: SessionGitOperation,
    max_stdout_bytes: usize,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<(Vec<u8>, bool), SessionGitError> {
    let output = run_hardened_git_command(
        ConfigInspectTarget::WorkTreeDir(repo_dir),
        HardeningProfile::Offline,
        READONLY_EXTRA_OVERRIDES,
        GitExecLimits {
            max_stdout_bytes,
            max_stderr_bytes: MAX_STDERR_BYTES,
            allow_stdout_truncation: true,
            timeout: READONLY_GIT_TIMEOUT,
        },
        move |cmd| configure(cmd.current_dir(repo_dir)),
    )
    .map(CappedGitOutput::from)
    .map_err(|err| map_hardened_error(operation, err))?;
    if output.stdout_truncated || output.status.success() {
        return Ok((output.stdout, output.stdout_truncated));
    }
    Err(map_failed_git_output(operation, &output))
}

pub(super) fn run_git_network_checked(
    repo_dir: &Path,
    operation: SessionGitOperation,
    prompt_ctx: Option<&GitPromptExecContext>,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CappedGitOutput, SessionGitError> {
    let output = if let Some(prompt_ctx) = prompt_ctx {
        run_hardened_git_command_cancellable(
            ConfigInspectTarget::WorkTreeDir(repo_dir),
            HardeningProfile::Network {
                allow_protocols: protocol_policy::ALLOWED_NETWORK_PROTOCOLS,
                inherit_global_config: true,
            },
            &[("credential.interactive", "auto")],
            GitOutputBounds {
                max_stdout_bytes: MAX_SYNC_OUTPUT_BYTES,
                max_stderr_bytes: MAX_STDERR_BYTES,
                allow_stdout_truncation: true,
            },
            GitExecWait::Cancellable(prompt_ctx.cancel_token()),
            move |cmd| configure(prompt_ctx.apply_to_command(cmd.current_dir(repo_dir))),
        )
    } else {
        let inherited_ssh = std::env::var("GIT_SSH_COMMAND").ok();
        let ssh_command = build_batch_ssh_command(inherited_ssh.as_deref());
        run_hardened_git_command(
            ConfigInspectTarget::WorkTreeDir(repo_dir),
            HardeningProfile::Network {
                allow_protocols: protocol_policy::ALLOWED_NETWORK_PROTOCOLS,
                inherit_global_config: true,
            },
            &[],
            GitExecLimits {
                max_stdout_bytes: MAX_SYNC_OUTPUT_BYTES,
                max_stderr_bytes: MAX_STDERR_BYTES,
                allow_stdout_truncation: true,
                timeout: NETWORK_GIT_TIMEOUT,
            },
            move |cmd| {
                configure(
                    cmd.current_dir(repo_dir)
                        .env("GIT_SSH_COMMAND", &ssh_command),
                )
            },
        )
    }
    .map(CappedGitOutput::from)
    .map_err(|err| map_hardened_error(operation, err))?;
    if output.status.success() {
        return Ok(output);
    }
    Err(map_failed_git_output(operation, &output))
}

pub(super) fn is_dubious_ownership_error(stderr: &str) -> bool {
    is_dubious_ownership_stderr(stderr)
}

fn map_failed_git_output(
    operation: SessionGitOperation,
    output: &CappedGitOutput,
) -> SessionGitError {
    let stderr_text = String::from_utf8_lossy(&output.stderr);
    if output.status.code() == Some(128) && is_dubious_ownership_error(&stderr_text) {
        return SessionGitError::DubiousOwnership;
    }
    SessionGitError::GitCommandFailed {
        operation,
        status: output.status.code(),
        stderr: extract_concise_git_error(output),
    }
}

pub(crate) fn extract_concise_git_error(output: &CappedGitOutput) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let source = if stderr.trim().is_empty() {
        String::from_utf8_lossy(&output.stdout)
    } else {
        stderr
    };
    summarize_git_error_text(&source)
}

pub(crate) fn summarize_git_error_text(raw: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for segment in raw.split('\n') {
        let resolved = segment
            .rsplit('\r')
            .map(str::trim)
            .find(|candidate| !candidate.is_empty());
        if let Some(line) = resolved {
            lines.push(line);
        }
    }
    if lines.is_empty() {
        return String::new();
    }

    let keep_head = lines.len() <= MAX_ERROR_LINES || starts_with_git_error_prefix(lines[0]);
    let candidate_lines: &[&str] = if keep_head {
        &lines[..lines.len().min(MAX_ERROR_LINES)]
    } else {
        &lines[lines.len() - MAX_ERROR_LINES..]
    };

    let redacted_lines: Vec<String> = candidate_lines
        .iter()
        .map(|line| redact_url_credentials(line))
        .collect();

    let joined = if keep_head {
        redacted_lines.join("\n")
    } else {
        join_tail_lines_within_budget(&redacted_lines, MAX_ERROR_MESSAGE_CHARS)
    };
    truncate_error_message(&joined, MAX_ERROR_MESSAGE_CHARS)
}

fn join_tail_lines_within_budget(lines: &[String], max_chars: usize) -> String {
    let mut kept_rev: Vec<&str> = Vec::new();
    let mut used_chars = 0_usize;
    for line in lines.iter().rev() {
        let line_chars = line.chars().count();
        let separator = usize::from(!kept_rev.is_empty());
        if !kept_rev.is_empty() && used_chars + separator + line_chars > max_chars {
            break;
        }
        kept_rev.push(line.as_str());
        used_chars += separator + line_chars;
    }
    kept_rev.reverse();
    kept_rev.join("\n")
}

fn starts_with_git_error_prefix(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.starts_with("fatal:") || lower.starts_with("error:")
}

fn truncate_error_message(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let mut prefix = String::new();
    for _ in 0..max_chars {
        if let Some(ch) = chars.next() {
            prefix.push(ch);
        } else {
            return text.to_owned();
        }
    }
    if chars.next().is_some() {
        let trimmed = prefix.trim_end();
        format!("{trimmed}...")
    } else {
        prefix
    }
}

pub(crate) fn redact_url_credentials(input: &str) -> String {
    let authority_redacted = redact_url_authority_credentials(input);
    redact_query_string_tokens(&authority_redacted)
}

fn redact_url_authority_credentials(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0_usize;

    while let Some(rel_sep) = input[cursor..].find("://") {
        let sep_idx = cursor + rel_sep;
        let auth_start = sep_idx + 3;
        if !has_valid_scheme_before(bytes, sep_idx) {
            out.push_str(&input[cursor..auth_start]);
            cursor = auth_start;
            continue;
        }
        let rest = &input[auth_start..];
        let auth_end_rel = rest
            .find(|ch: char| {
                ch.is_whitespace()
                    || matches!(
                        ch,
                        '/' | '?' | '#' | '\'' | '"' | '`' | '<' | '>' | '(' | ')' | '[' | ']'
                    )
            })
            .unwrap_or(rest.len());
        let authority = &rest[..auth_end_rel];
        out.push_str(&input[cursor..auth_start]);
        if let Some(at_idx) = authority.rfind('@') {
            out.push_str("***@");
            out.push_str(&authority[at_idx + 1..]);
        } else {
            out.push_str(authority);
        }
        cursor = auth_start + auth_end_rel;
    }

    out.push_str(&input[cursor..]);
    out
}

fn redact_query_string_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0_usize;

    while let Some(rel_delim) = input[cursor..].find(['?', '&']) {
        let delim_idx = cursor + rel_delim;
        let key_start = delim_idx + 1;
        out.push_str(&input[cursor..key_start]);

        let rest = &input[key_start..];
        let Some(eq_rel) = rest.find('=') else {
            cursor = key_start;
            continue;
        };
        let key = &rest[..eq_rel];
        if !is_valid_query_param_name(key) {
            cursor = key_start;
            continue;
        }

        let value_start = key_start + eq_rel + 1;
        let value_rest = &input[value_start..];
        let value_end_rel = value_rest
            .find(|ch: char| {
                ch.is_whitespace()
                    || matches!(
                        ch,
                        '&' | '#' | '\'' | '"' | '`' | '<' | '>' | '(' | ')' | '[' | ']'
                    )
            })
            .unwrap_or(value_rest.len());
        let value = &value_rest[..value_end_rel];

        out.push_str(key);
        out.push('=');
        if is_sensitive_query_param(key) && !value.is_empty() {
            out.push_str("***");
        } else {
            out.push_str(value);
        }
        cursor = value_start + value_end_rel;
    }

    out.push_str(&input[cursor..]);
    out
}

fn is_valid_query_param_name(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn is_sensitive_query_param(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "access_token"
            | "private_token"
            | "token"
            | "api_key"
            | "apikey"
            | "key"
            | "secret"
            | "password"
            | "passwd"
            | "auth"
    ) || lower.ends_with("_token")
        || lower.ends_with("-token")
        || lower.ends_with("_secret")
        || lower.ends_with("-secret")
        || lower.ends_with("_password")
        || lower.ends_with("-password")
        || lower.ends_with("_api_key")
        || lower.ends_with("-api-key")
}

fn has_valid_scheme_before(bytes: &[u8], sep_idx: usize) -> bool {
    if sep_idx == 0 {
        return false;
    }
    let mut start = sep_idx;
    while start > 0 {
        let b = bytes[start - 1];
        if b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.') {
            start -= 1;
        } else {
            break;
        }
    }
    start < sep_idx && bytes[start].is_ascii_alphabetic()
}

#[cfg(not(test))]
mod protocol_policy {
    pub(super) const ALLOWED_NETWORK_PROTOCOLS: &str = super::PRODUCTION_ALLOWED_PROTOCOLS;
}

#[cfg(test)]
mod protocol_policy {
    pub(super) const ALLOWED_NETWORK_PROTOCOLS: &str = "https:ssh:file";
}
