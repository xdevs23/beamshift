// SPDX-License-Identifier: AGPL-3.0-only

use std::path::Path;

use crate::code_review::diff::{map_failed_git_output, run_git_raw, run_git_raw_window};
use crate::code_review::git_safety::ResolvedConfinedGitRepo;

use super::error::GitToolError;

const UTF8_LOOKAHEAD_BYTES: usize = 4;
const REV_LIST_PROBE_MAX_BYTES: usize = 128;

pub(super) struct GitExecutionResult {
    pub(super) git_root: String,
    pub(super) scope_path: String,
    pub(super) output: String,
    pub(super) offset_bytes: usize,
    pub(super) truncated: bool,
    pub(super) next_offset_bytes: Option<usize>,
}

pub(super) fn run_paged_git_op(
    resolved: &ResolvedConfinedGitRepo,
    operation: &'static str,
    offset_bytes: usize,
    max_bytes: usize,
    args: &[&str],
) -> Result<GitExecutionResult, GitToolError> {
    let read_cap = max_bytes.saturating_add(UTF8_LOOKAHEAD_BYTES);
    let out = run_git_raw_window(
        resolved.git_root_dir.as_path(),
        operation,
        offset_bytes,
        read_cap,
        true,
        args,
    )
    .map_err(|err| GitToolError::Inspect(Box::new(err)))?;
    if !out.stdout_truncated && !out.status.success() {
        return Err(GitToolError::Inspect(Box::new(map_failed_git_output(
            operation, &out,
        ))));
    }
    if out.stdout_skipped_bytes < offset_bytes {
        return Err(GitToolError::OffsetOutOfRange {
            offset_bytes,
            size_bytes: out.stdout_skipped_bytes,
        });
    }
    let (output, consumed, truncated) =
        decode_bounded_utf8_page(&out.stdout, out.stdout_truncated, offset_bytes, max_bytes)?;
    let next_offset_bytes = if truncated {
        Some(
            offset_bytes
                .checked_add(consumed)
                .ok_or(GitToolError::OffsetOverflow)?,
        )
    } else {
        None
    };
    Ok(GitExecutionResult {
        git_root: resolved.git_root_rel_to_workspace.clone(),
        scope_path: resolved.pathspec().to_owned(),
        output,
        offset_bytes,
        truncated,
        next_offset_bytes,
    })
}

pub(super) fn has_more_commits_after_limit(
    root_path: &Path,
    resolved_rev_spec: &str,
    pathspec: &str,
    limit: u32,
) -> Result<bool, GitToolError> {
    let skip_arg = format!("--skip={limit}");
    let out = run_git_raw(
        root_path,
        "rev-list",
        REV_LIST_PROBE_MAX_BYTES,
        true,
        &[
            "rev-list",
            "-n",
            "1",
            &skip_arg,
            resolved_rev_spec,
            "--",
            pathspec,
        ],
    )
    .map_err(|err| GitToolError::Inspect(Box::new(err)))?;
    if !out.stdout_truncated && !out.status.success() {
        return Err(GitToolError::Inspect(Box::new(map_failed_git_output(
            "rev-list", &out,
        ))));
    }
    Ok(!out.stdout.is_empty())
}

fn decode_bounded_utf8_page(
    raw: &[u8],
    has_more_raw: bool,
    offset_bytes: usize,
    max_bytes: usize,
) -> Result<(String, usize, bool), GitToolError> {
    if raw.is_empty() {
        return Ok((String::new(), 0, false));
    }
    let mut out = String::new();
    let mut pos = 0_usize;
    let replacement_len = char::REPLACEMENT_CHARACTER.len_utf8();

    while pos < raw.len() {
        match std::str::from_utf8(&raw[pos..]) {
            Ok(valid) => {
                let remaining = max_bytes - out.len();
                if valid.len() <= remaining {
                    out.push_str(valid);
                    pos = raw.len();
                } else {
                    let end = floor_char_boundary(valid, remaining);
                    if end == 0 && out.is_empty() {
                        return Err(GitToolError::MaxBytesTooSmall {
                            max_bytes,
                            offset_bytes,
                        });
                    }
                    out.push_str(&valid[..end]);
                    pos += end;
                }
                break;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0
                    && let Ok(valid) = std::str::from_utf8(&raw[pos..pos + valid_len])
                {
                    let remaining = max_bytes - out.len();
                    if valid.len() > remaining {
                        let end = floor_char_boundary(valid, remaining);
                        if end == 0 && out.is_empty() {
                            return Err(GitToolError::MaxBytesTooSmall {
                                max_bytes,
                                offset_bytes,
                            });
                        }
                        out.push_str(&valid[..end]);
                        pos += end;
                        break;
                    }
                    out.push_str(valid);
                    pos += valid.len();
                }
                match err.error_len() {
                    Some(bad_len) => {
                        if out.len() + replacement_len > max_bytes {
                            if out.is_empty() {
                                return Err(GitToolError::MaxBytesTooSmall {
                                    max_bytes,
                                    offset_bytes,
                                });
                            }
                            break;
                        }
                        out.push(char::REPLACEMENT_CHARACTER);
                        pos += bad_len;
                    }
                    None if !has_more_raw => {
                        if out.len() + replacement_len > max_bytes {
                            if out.is_empty() {
                                return Err(GitToolError::MaxBytesTooSmall {
                                    max_bytes,
                                    offset_bytes,
                                });
                            }
                            break;
                        }
                        out.push(char::REPLACEMENT_CHARACTER);
                        pos = raw.len();
                        break;
                    }
                    None => {
                        if out.is_empty() {
                            return Err(GitToolError::MaxBytesTooSmall {
                                max_bytes,
                                offset_bytes,
                            });
                        }
                        break;
                    }
                }
            }
        }
    }

    let truncated = has_more_raw || pos < raw.len();
    Ok((out, pos, truncated))
}

fn floor_char_boundary(text: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}
