// SPDX-License-Identifier: AGPL-3.0-only

use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use tracing::warn;

use super::{SessionGitError, SessionGitOperation};

pub(crate) const MAX_STATUS_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_DIFF_BYTES: usize = 512 * 1024;
pub(super) const MAX_SYNC_OUTPUT_BYTES: usize = 512 * 1024;
pub(super) const MAX_STDERR_BYTES: usize = 512 * 1024;
pub(crate) const MAX_SMALL_OUTPUT_BYTES: usize = 64 * 1024;
pub(super) const READONLY_GIT_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const NETWORK_GIT_TIMEOUT: Duration = Duration::from_secs(120);
pub(super) const PRODUCTION_ALLOWED_PROTOCOLS: &str = "https:ssh";

const MAX_ERROR_LINES: usize = 8;
const MAX_ERROR_MESSAGE_CHARS: usize = 600;
const POST_KILL_STDERR_GRACE: Duration = Duration::from_millis(50);
const CHILD_WAIT_POLL_STEP: Duration = Duration::from_millis(10);

pub(crate) struct CappedGitOutput {
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
    pub(crate) status: ExitStatus,
    pub(super) stdout_truncated: bool,
}

struct StdoutCapture {
    bytes: Vec<u8>,
    truncated: bool,
}

struct StderrCapture {
    bytes: Vec<u8>,
    truncated: bool,
}

enum PipeEvent {
    Stdout(io::Result<StdoutCapture>),
    Stderr(io::Result<StderrCapture>),
}

fn configure_readonly_git_command<'a>(cmd: &'a mut Command, repo_dir: &Path) -> &'a mut Command {
    cmd.current_dir(repo_dir)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_PAGER", "cat")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env_remove("GIT_CONFIG_COUNT")
        .stdin(Stdio::null())
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "core.sshCommand=/bin/false",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "core.quotePath=false",
            "-c",
            "core.askPass=",
            "-c",
            "core.pager=cat",
            "-c",
            "color.ui=false",
            "-c",
            "diff.suppressBlankEmpty=false",
            "-c",
            "diff.noprefix=false",
            "-c",
            "diff.external=",
            "-c",
            "filter.lfs.clean=",
            "-c",
            "filter.lfs.smudge=",
            "-c",
            "filter.lfs.process=",
        ])
}

fn configure_network_git_command<'a>(cmd: &'a mut Command, repo_dir: &Path) -> &'a mut Command {
    let inherited_ssh = std::env::var("GIT_SSH_COMMAND").ok();
    let ssh_command = build_batch_ssh_command(inherited_ssh.as_deref());
    cmd.current_dir(repo_dir)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env(
            "GIT_ALLOW_PROTOCOL",
            protocol_policy::ALLOWED_NETWORK_PROTOCOLS,
        )
        .env("GIT_SSH_COMMAND", ssh_command)
        .stdin(Stdio::null())
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "core.askPass=",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "credential.interactive=never",
        ])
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

fn read_stdout_capped(mut stdout: impl Read, max_bytes: usize) -> io::Result<StdoutCapture> {
    let mut bytes = Vec::new();
    let max_read = u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let read_len = stdout.by_ref().take(max_read).read_to_end(&mut bytes)?;
    let truncated = read_len > max_bytes;
    if truncated {
        bytes.truncate(max_bytes);
    }
    Ok(StdoutCapture { bytes, truncated })
}

fn read_stderr_capped_and_drain(
    mut stderr: impl Read,
    max_bytes: usize,
) -> io::Result<StderrCapture> {
    let mut bytes = Vec::new();
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let read_len = stderr.by_ref().take(limit).read_to_end(&mut bytes)?;
    if read_len > max_bytes {
        bytes.truncate(max_bytes);
    }
    let drained = io::copy(&mut stderr, &mut io::sink())?;
    Ok(StderrCapture {
        bytes,
        truncated: drained > 0,
    })
}

fn kill_and_reap(child: &mut Child, operation: SessionGitOperation) -> io::Result<ExitStatus> {
    if let Err(err) = child.kill()
        && err.kind() != io::ErrorKind::InvalidInput
    {
        warn!(%operation, %err, "failed to terminate git process");
    }
    child.wait()
}

fn kill_and_reap_best_effort(child: &mut Child, operation: SessionGitOperation) {
    if let Err(err) = kill_and_reap(child, operation) {
        warn!(%operation, %err, "failed to reap terminated git process");
    }
}

fn collect_stderr_after_kill(rx: &Receiver<PipeEvent>, existing: Option<StderrCapture>) -> Vec<u8> {
    if let Some(capture) = existing {
        return capture.bytes;
    }
    match rx.recv_timeout(POST_KILL_STDERR_GRACE) {
        Ok(PipeEvent::Stderr(Ok(capture))) => capture.bytes,
        Ok(PipeEvent::Stdout(_) | PipeEvent::Stderr(Err(_)))
        | Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => Vec::new(),
    }
}

fn wait_child_with_deadline(
    child: &mut Child,
    deadline: Instant,
    operation: SessionGitOperation,
    timeout: Duration,
) -> Result<ExitStatus, SessionGitError> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    kill_and_reap_best_effort(child, operation);
                    return Err(SessionGitError::TimedOut { operation, timeout });
                }
                thread::sleep(remaining.min(CHILD_WAIT_POLL_STEP));
            }
            Err(source) => {
                kill_and_reap_best_effort(child, operation);
                return Err(SessionGitError::ReadGitOutput { operation, source });
            }
        }
    }
}

pub(super) fn run_command_with_timeout(
    cmd: &mut Command,
    operation: SessionGitOperation,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    allow_stdout_truncation: bool,
    timeout: Duration,
) -> Result<CappedGitOutput, SessionGitError> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| SessionGitError::SpawnGit { operation, source })?;

    let deadline = Instant::now() + timeout;
    let (tx, rx) = mpsc::channel::<PipeEvent>();

    let stdout_handle = child.stdout.take().map(|stdout| {
        let sender = tx.clone();
        thread::spawn(move || {
            let result = read_stdout_capped(stdout, max_stdout_bytes);
            if sender.send(PipeEvent::Stdout(result)).is_err() {}
        })
    });

    let stderr_handle = child.stderr.take().map(|stderr| {
        let sender = tx.clone();
        thread::spawn(move || {
            let result = read_stderr_capped_and_drain(stderr, max_stderr_bytes);
            if sender.send(PipeEvent::Stderr(result)).is_err() {}
        })
    });
    drop(tx);

    let mut stdout_capture = stdout_handle.is_none().then_some(StdoutCapture {
        bytes: Vec::new(),
        truncated: false,
    });
    let mut stderr_capture = stderr_handle.is_none().then_some(StderrCapture {
        bytes: Vec::new(),
        truncated: false,
    });

    while stdout_capture.is_none() || stderr_capture.is_none() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            kill_and_reap_best_effort(&mut child, operation);
            return Err(SessionGitError::TimedOut { operation, timeout });
        }
        match rx.recv_timeout(remaining) {
            Ok(PipeEvent::Stdout(Ok(capture))) => {
                let truncated = capture.truncated;
                stdout_capture = Some(capture);
                if truncated {
                    let status = kill_and_reap(&mut child, operation)
                        .map_err(|source| SessionGitError::ReadGitOutput { operation, source })?;
                    if !allow_stdout_truncation {
                        return Err(SessionGitError::OutputTooLarge { operation });
                    }
                    let stderr_bytes = collect_stderr_after_kill(&rx, stderr_capture);
                    let stdout_bytes = stdout_capture.map_or_else(Vec::new, |item| item.bytes);
                    return Ok(CappedGitOutput {
                        stdout: stdout_bytes,
                        stderr: stderr_bytes,
                        status,
                        stdout_truncated: true,
                    });
                }
            }
            Ok(PipeEvent::Stdout(Err(source)) | PipeEvent::Stderr(Err(source))) => {
                kill_and_reap_best_effort(&mut child, operation);
                return Err(SessionGitError::ReadGitOutput { operation, source });
            }
            Ok(PipeEvent::Stderr(Ok(capture))) => {
                if capture.truncated {
                    warn!(%operation, "git stderr exceeded retained cap and was drained");
                }
                stderr_capture = Some(capture);
            }
            Err(RecvTimeoutError::Timeout) => {
                kill_and_reap_best_effort(&mut child, operation);
                return Err(SessionGitError::TimedOut { operation, timeout });
            }
            Err(RecvTimeoutError::Disconnected) => {
                kill_and_reap_best_effort(&mut child, operation);
                return Err(SessionGitError::ReadGitOutput {
                    operation,
                    source: io::Error::other("git output reader terminated unexpectedly"),
                });
            }
        }
    }

    let status = wait_child_with_deadline(&mut child, deadline, operation, timeout)?;

    if let Some(handle) = stdout_handle
        && handle.join().is_err()
    {
        warn!(%operation, "git stdout reader thread panicked");
    }
    if let Some(handle) = stderr_handle
        && handle.join().is_err()
    {
        warn!(%operation, "git stderr reader thread panicked");
    }

    let stdout_bytes = stdout_capture.map_or_else(Vec::new, |item| item.bytes);
    let stderr_bytes = stderr_capture.map_or_else(Vec::new, |item| item.bytes);

    Ok(CappedGitOutput {
        stdout: stdout_bytes,
        stderr: stderr_bytes,
        status,
        stdout_truncated: false,
    })
}

pub(crate) fn run_git_readonly_raw(
    repo_dir: &Path,
    operation: SessionGitOperation,
    max_stdout_bytes: usize,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CappedGitOutput, SessionGitError> {
    let mut cmd = Command::new("git");
    let prepared = configure(configure_readonly_git_command(&mut cmd, repo_dir));
    run_command_with_timeout(
        prepared,
        operation,
        max_stdout_bytes,
        MAX_STDERR_BYTES,
        false,
        READONLY_GIT_TIMEOUT,
    )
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
    let mut cmd = Command::new("git");
    let prepared = configure(configure_readonly_git_command(&mut cmd, repo_dir));
    let output = run_command_with_timeout(
        prepared,
        operation,
        max_stdout_bytes,
        MAX_STDERR_BYTES,
        true,
        READONLY_GIT_TIMEOUT,
    )?;
    if output.stdout_truncated || output.status.success() {
        return Ok((output.stdout, output.stdout_truncated));
    }
    Err(map_failed_git_output(operation, &output))
}

pub(super) fn run_git_network_checked(
    repo_dir: &Path,
    operation: SessionGitOperation,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CappedGitOutput, SessionGitError> {
    let mut cmd = Command::new("git");
    let prepared = configure(configure_network_git_command(&mut cmd, repo_dir));
    let output = run_command_with_timeout(
        prepared,
        operation,
        MAX_SYNC_OUTPUT_BYTES,
        MAX_STDERR_BYTES,
        true,
        NETWORK_GIT_TIMEOUT,
    )?;
    if output.status.success() {
        return Ok(output);
    }
    Err(map_failed_git_output(operation, &output))
}

pub(super) fn is_dubious_ownership_error(stderr: &str) -> bool {
    stderr.to_ascii_lowercase().contains("dubious ownership")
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

pub(super) fn summarize_git_error_text(raw: &str) -> String {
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
