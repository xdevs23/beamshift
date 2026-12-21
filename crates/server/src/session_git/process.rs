// SPDX-License-Identifier: AGPL-3.0-only

use std::io::{self, Read};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;

use tracing::warn;

use super::{SessionGitError, SessionGitOperation};

pub(super) const MAX_STATUS_BYTES: usize = 4 * 1024 * 1024;
pub(super) const MAX_DIFF_BYTES: usize = 512 * 1024;
pub(super) const MAX_SYNC_OUTPUT_BYTES: usize = 512 * 1024;
pub(super) const MAX_STDERR_BYTES: usize = 512 * 1024;
pub(super) const MAX_SMALL_OUTPUT_BYTES: usize = 64 * 1024;

pub(super) struct CappedGitOutput {
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
    pub(super) status: ExitStatus,
    pub(super) stdout_truncated: bool,
}

fn configure_readonly_git_command<'a>(cmd: &'a mut Command, repo_dir: &Path) -> &'a mut Command {
    cmd.current_dir(repo_dir)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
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
            "core.quotePath=false",
        ])
}

fn configure_network_git_command<'a>(cmd: &'a mut Command, repo_dir: &Path) -> &'a mut Command {
    let base = cmd
        .current_dir(repo_dir)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "https:ssh:file")
        .stdin(Stdio::null())
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.untrackedCache=false",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "credential.interactive=never",
        ]);
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        base.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
    } else {
        base
    }
}

fn run_command_capped(
    cmd: &mut Command,
    operation: SessionGitOperation,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    allow_stdout_truncation: bool,
) -> Result<CappedGitOutput, SessionGitError> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| SessionGitError::SpawnGit { operation, source })?;

    let stderr_handle = child.stderr.take().map(|stderr| {
        thread::spawn(move || -> io::Result<Vec<u8>> {
            let mut buf = Vec::new();
            let limit = u64::try_from(max_stderr_bytes).unwrap_or(u64::MAX);
            let read_len = stderr.take(limit).read_to_end(&mut buf)?;
            if read_len > max_stderr_bytes {
                buf.truncate(max_stderr_bytes);
            }
            Ok(buf)
        })
    });

    let mut stdout_buf = Vec::new();
    let max_read = u64::try_from(max_stdout_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let read_bytes = match child.stdout.take() {
        Some(stdout) => stdout
            .take(max_read)
            .read_to_end(&mut stdout_buf)
            .map_err(|source| SessionGitError::ReadGitOutput { operation, source })?,
        None => 0,
    };

    let stdout_truncated = read_bytes > max_stdout_bytes;
    if stdout_truncated {
        stdout_buf.truncate(max_stdout_bytes);
        if let Err(err) = child.kill()
            && err.kind() != io::ErrorKind::InvalidInput
        {
            warn!(%operation, %err, "failed to terminate git process after output cap");
        }
    }

    let status = child
        .wait()
        .map_err(|source| SessionGitError::ReadGitOutput { operation, source })?;

    let stderr_bytes = match stderr_handle {
        Some(handle) => match handle.join() {
            Ok(Ok(buf)) => buf,
            Ok(Err(source)) => {
                return Err(SessionGitError::ReadGitOutput { operation, source });
            }
            Err(panic_payload) => {
                let detail = panic_payload
                    .downcast_ref::<&str>()
                    .copied()
                    .or_else(|| panic_payload.downcast_ref::<String>().map(String::as_str))
                    .unwrap_or("unknown panic");
                return Err(SessionGitError::ReadGitOutput {
                    operation,
                    source: io::Error::other(format!("git stderr reader panicked: {detail}")),
                });
            }
        },
        None => Vec::new(),
    };

    if stdout_truncated && !allow_stdout_truncation {
        return Err(SessionGitError::OutputTooLarge { operation });
    }

    Ok(CappedGitOutput {
        stdout: stdout_buf,
        stderr: stderr_bytes,
        status,
        stdout_truncated,
    })
}

pub(super) fn run_git_readonly_raw(
    repo_dir: &Path,
    operation: SessionGitOperation,
    max_stdout_bytes: usize,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CappedGitOutput, SessionGitError> {
    let mut cmd = Command::new("git");
    let prepared = configure(configure_readonly_git_command(&mut cmd, repo_dir));
    run_command_capped(
        prepared,
        operation,
        max_stdout_bytes,
        MAX_STDERR_BYTES,
        false,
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
    Err(SessionGitError::GitCommandFailed {
        operation,
        status: output.status.code(),
        stderr: extract_concise_git_error(&output),
    })
}

pub(super) fn run_git_readonly_stdout_capped(
    repo_dir: &Path,
    operation: SessionGitOperation,
    max_stdout_bytes: usize,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<(Vec<u8>, bool), SessionGitError> {
    let mut cmd = Command::new("git");
    let prepared = configure(configure_readonly_git_command(&mut cmd, repo_dir));
    let output = run_command_capped(
        prepared,
        operation,
        max_stdout_bytes,
        MAX_STDERR_BYTES,
        true,
    )?;
    if output.stdout_truncated || output.status.success() {
        return Ok((output.stdout, output.stdout_truncated));
    }
    Err(SessionGitError::GitCommandFailed {
        operation,
        status: output.status.code(),
        stderr: extract_concise_git_error(&output),
    })
}

pub(super) fn run_git_network_checked(
    repo_dir: &Path,
    operation: SessionGitOperation,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CappedGitOutput, SessionGitError> {
    let mut cmd = Command::new("git");
    let prepared = configure(configure_network_git_command(&mut cmd, repo_dir));
    let output = run_command_capped(
        prepared,
        operation,
        MAX_SYNC_OUTPUT_BYTES,
        MAX_STDERR_BYTES,
        true,
    )?;
    if output.status.success() {
        return Ok(output);
    }
    Err(SessionGitError::GitCommandFailed {
        operation,
        status: output.status.code(),
        stderr: extract_concise_git_error(&output),
    })
}

pub(super) fn extract_concise_git_error(output: &CappedGitOutput) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let trimmed_stderr = stderr.trim();
    if trimmed_stderr.is_empty() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        return redact_url_credentials(stdout.trim());
    }
    redact_url_credentials(trimmed_stderr)
}

pub(crate) fn redact_url_credentials(input: &str) -> String {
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
