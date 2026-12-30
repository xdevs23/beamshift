// SPDX-License-Identifier: AGPL-3.0-only

use std::path::Path;

use super::diff::{DiffInspectError, map_failed_git_output, run_git_raw};

const MAX_REV_PARSE_STDOUT_BYTES: usize = 512;

pub(crate) fn validate_git_ref(raw: &str, allow_range: bool) -> Result<String, &'static str> {
    if raw.is_empty() {
        return Err("ref cannot be empty.");
    }
    if raw.starts_with('-') {
        return Err("ref cannot start with '-'.");
    }
    if raw.chars().any(char::is_control) {
        return Err("ref cannot contain control characters.");
    }
    if raw.chars().any(char::is_whitespace) {
        return Err("ref cannot contain whitespace.");
    }
    if raw.contains(':') {
        return Err("ref cannot contain ':'.");
    }
    if contains_forbidden_rev_suffix(raw) {
        return Err("ref cannot contain non-commit range suffixes ('^!', '^-', '^@').");
    }
    if raw.contains("..") {
        if !allow_range {
            return Err("ref cannot be a revision range.");
        }
        validate_range_syntax(raw)?;
    }
    Ok(raw.to_owned())
}

fn contains_forbidden_rev_suffix(raw: &str) -> bool {
    raw.contains("^!") || raw.contains("^-") || raw.contains("^@")
}

fn split_range(raw: &str) -> Option<(&str, &'static str, &str)> {
    if let Some((left, right)) = raw.split_once("...") {
        Some((left, "...", right))
    } else if let Some((left, right)) = raw.split_once("..") {
        Some((left, "..", right))
    } else {
        None
    }
}

fn validate_range_syntax(raw: &str) -> Result<(), &'static str> {
    let Some((left, _sep, right)) = split_range(raw) else {
        return Err("invalid revision range syntax.");
    };
    if left.contains("..") || right.contains("..") || left.ends_with('.') || right.starts_with('.')
    {
        return Err("invalid revision range syntax.");
    }
    if left.is_empty() && right.is_empty() {
        return Err("revision range must specify at least one endpoint.");
    }
    for endpoint in [left, right] {
        if !endpoint.is_empty() && endpoint.starts_with('-') {
            return Err("range endpoint cannot start with '-'.");
        }
    }
    Ok(())
}

pub(crate) fn resolve_commit_oid(root_path: &Path, rev: &str) -> Result<String, DiffInspectError> {
    let validated =
        validate_git_ref(rev, false).map_err(|reason| DiffInspectError::InvalidBaseRef {
            raw: rev.to_owned(),
            reason,
        })?;
    let commit_spec = format!("{validated}^{{commit}}");
    let out = run_git_raw(
        root_path,
        "rev-parse",
        MAX_REV_PARSE_STDOUT_BYTES,
        false,
        &["rev-parse", "--verify", "--end-of-options", &commit_spec],
    )?;
    if !out.status.success() {
        return Err(map_failed_git_output("rev-parse", &out));
    }
    let resolved = std::str::from_utf8(&out.stdout)
        .map_err(|_| DiffInspectError::InvalidBaseRef {
            raw: rev.to_owned(),
            reason: "resolved object ID is not valid UTF-8.",
        })?
        .trim();
    if !is_hex_oid(resolved) {
        return Err(DiffInspectError::InvalidBaseRef {
            raw: rev.to_owned(),
            reason: "revision did not resolve to a single commit OID.",
        });
    }
    Ok(resolved.to_owned())
}

pub(crate) fn resolve_commit_rev_spec(
    root_path: &Path,
    rev_spec: &str,
    allow_range: bool,
) -> Result<String, DiffInspectError> {
    let validated = validate_git_ref(rev_spec, allow_range).map_err(|reason| {
        DiffInspectError::InvalidBaseRef {
            raw: rev_spec.to_owned(),
            reason,
        }
    })?;
    if let Some((left, sep, right)) = split_range(&validated) {
        let left_rev = if left.is_empty() { "HEAD" } else { left };
        let right_rev = if right.is_empty() { "HEAD" } else { right };
        let left_oid = resolve_commit_oid(root_path, left_rev)?;
        let right_oid = resolve_commit_oid(root_path, right_rev)?;
        return Ok(format!("{left_oid}{sep}{right_oid}"));
    }
    resolve_commit_oid(root_path, &validated)
}

fn is_hex_oid(raw: &str) -> bool {
    matches!(raw.len(), 40 | 64)
        && raw
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
