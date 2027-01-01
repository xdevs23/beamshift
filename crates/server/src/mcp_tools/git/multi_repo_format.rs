// SPDX-License-Identifier: AGPL-3.0-only

use crate::mcp_tools::workspace_scope::CallerWorkspaceScope;
use crate::workspace_vcs::WorkspaceVcsTopology;
use crate::workspace_vcs::scan::{MultiRepoDirtyScan, ScanCapReason};

use super::error::GitToolError;
use super::multi_repo::{CollectedMultiRepoDiffs, MultiRepoDiffRequest};
use super::schema::{GitDiffOutput, GitStatusOutput};

pub(super) fn build_plain_dir_status(
    scope: &CallerWorkspaceScope,
    target_rel: &str,
    topology_str: &'static str,
    offset_bytes: usize,
    max_bytes: usize,
) -> Result<GitStatusOutput, GitToolError> {
    let full =
        "Workspace directory is a plain directory (no Git repository or .repo manifest detected).";
    let (output, truncated, next_offset_bytes) = slice_utf8_page(full, offset_bytes, max_bytes)?;
    Ok(GitStatusOutput {
        workspace_subdir: scope.confined_subdir.clone(),
        git_root: String::new(),
        scope_path: scope_path_label(target_rel),
        output,
        offset_bytes,
        truncated,
        next_offset_bytes,
        workspace_topology: Some(topology_str),
        total_repos: Some(0),
        scanned_repos: Some(0),
        scan_capped: Some(false),
        manifest_error: None,
        failed_repos: Vec::new(),
        sample_repos: Vec::new(),
        dirty_repos: Vec::new(),
    })
}

pub(super) fn build_plain_dir_diff(
    scope: &CallerWorkspaceScope,
    target_rel: &str,
    topology_str: &'static str,
    req: &MultiRepoDiffRequest,
) -> Result<GitDiffOutput, GitToolError> {
    if req.base_ref.is_some() {
        return Err(GitToolError::NotAGitRepo);
    }
    let full =
        "Workspace directory is a plain directory (no Git repository or .repo manifest detected).";
    let (output, truncated, next_offset_bytes) =
        slice_utf8_page(full, req.offset_bytes, req.max_bytes)?;
    Ok(GitDiffOutput {
        workspace_subdir: scope.confined_subdir.clone(),
        git_root: String::new(),
        scope_path: scope_path_label(target_rel),
        base_ref: None,
        staged: req.staged,
        stat_only: req.stat_only,
        output,
        offset_bytes: req.offset_bytes,
        truncated,
        next_offset_bytes,
        workspace_topology: Some(topology_str),
        total_repos: Some(0),
        scanned_repos: Some(0),
        scan_capped: Some(false),
        omitted_repos: None,
        manifest_error: None,
        sample_repos: Vec::new(),
    })
}

pub(super) fn format_multi_repo_status_summary(
    kind_str: &str,
    target_rel: &str,
    total_repos: usize,
    scan: &MultiRepoDirtyScan,
    sample_repos: &[String],
    manifest_error: Option<&str>,
) -> String {
    if let Some(err) = manifest_error {
        return format!(
            "Multi-repository workspace ({kind_str}): failed to parse .repo manifest ({err}). Repository cleanliness could not be verified."
        );
    }
    let mut lines = Vec::new();
    let cap_detail = match scan.cap_reason.map(ScanCapReason::as_str) {
        Some(reason) => format!(", capped by {reason}"),
        None if scan.capped => String::from(", capped"),
        None => String::new(),
    };
    lines.push(format!(
        "Multi-repository workspace ({kind_str}): {total_repos} repositories (scanned {}/{}{cap_detail}).",
        scan.scanned_repos, scan.total_repos
    ));
    if total_repos == 0 && !target_rel.is_empty() {
        lines.push(format!(
            "No Git repositories found under scoped path '{target_rel}'."
        ));
    } else if scan.dirty_repos.is_empty() && scan.failed_repos.is_empty() && !scan.capped {
        lines.push(String::from("All scanned repositories are clean."));
    } else if scan.dirty_repos.is_empty() {
        lines.push(String::from(
            "No dirty repositories reported among verified repositories, but full cleanliness was not confirmed.",
        ));
    } else {
        lines.push(format!("Dirty repositories ({}):", scan.dirty_repos.len()));
        for dirty in &scan.dirty_repos {
            let header = match dirty.branch_header.as_deref() {
                Some(branch) => format!(
                    "\n=== {} ({branch}) [{} entries] ===",
                    dirty.rel_path, dirty.total_dirty_entries
                ),
                None => format!(
                    "\n=== {} [{} entries] ===",
                    dirty.rel_path, dirty.total_dirty_entries
                ),
            };
            lines.push(header);
            for line in &dirty.status_lines {
                lines.push(format!("  {line}"));
            }
        }
    }
    if !scan.failed_repos.is_empty() {
        lines.push(format!(
            "\nFailed repository inspections ({}):",
            scan.failed_repos.len()
        ));
        for failed in &scan.failed_repos {
            lines.push(format!("  - {}: {}", failed.rel_path, failed.reason));
        }
    }
    if let Some(first_repo) = sample_repos.first() {
        lines.push(format!(
            "\nPass `path` (for example `{first_repo}`) to inspect a specific repository directly."
        ));
    }
    lines.join("\n")
}

pub(super) fn format_multi_repo_diff_output(
    kind_str: &str,
    target_rel: &str,
    scan: &MultiRepoDirtyScan,
    sample_repos: &[String],
    collected: &CollectedMultiRepoDiffs,
    manifest_error: Option<&str>,
) -> String {
    if let Some(err) = manifest_error {
        return format!(
            "Multi-repository workspace ({kind_str}): failed to parse .repo manifest ({err})."
        );
    }
    let mut parts = Vec::new();
    if collected.diffs.is_empty() {
        if scan.total_repos == 0 && !target_rel.is_empty() {
            parts.push(format!(
                "Multi-repository workspace ({kind_str}): no Git repositories found under scoped path '{target_rel}'."
            ));
        } else {
            parts.push(format!(
                "Multi-repository workspace ({kind_str}): no matching diffs across {} scanned of {} repositories.",
                scan.scanned_repos, scan.total_repos
            ));
        }
        if let Some(first) = sample_repos.first() {
            parts.push(format!(
                "Pass `path` (for example `{first}`) to inspect a specific repository."
            ));
        }
    } else {
        for (repo_rel, patch) in &collected.diffs {
            parts.push(format!("=== repo: {repo_rel} ===\n{}", patch.trim_end()));
        }
    }
    let mut notices = Vec::new();
    if scan.capped {
        let reason = scan.cap_reason.map_or("scan-limit", ScanCapReason::as_str);
        notices.push(format!(
            "status scan capped by {reason} (scanned {}/{} repositories)",
            scan.scanned_repos, scan.total_repos
        ));
    }
    if !scan.failed_repos.is_empty() {
        notices.push(format!(
            "{} repositories failed status inspection",
            scan.failed_repos.len()
        ));
    }
    if collected.omitted_repos > 0 {
        notices.push(format!(
            "{} dirty repositories omitted due to multi-repo diff limits",
            collected.omitted_repos
        ));
    }
    if !collected.failed_repos.is_empty() {
        notices.push(format!(
            "{} repositories failed diff inspection ({})",
            collected.failed_repos.len(),
            collected.failed_repos.join(", ")
        ));
    }
    if collected.hit_time_budget {
        notices.push(String::from("multi-repo diff time budget exceeded"));
    }
    if collected.any_repo_diff_truncated {
        notices.push(String::from(
            "one or more repository diffs were truncated at the per-repo byte limit",
        ));
    }
    if !notices.is_empty() {
        parts.push(format!(
            "\n[truncated: {}. Pass a specific repo-relative `path` to inspect full output.]",
            notices.join("; ")
        ));
    }
    parts.join("\n")
}

pub(super) fn format_multi_repo_guidance(
    tool: &str,
    topology: &str,
    total_repos: usize,
    sample_repos: &[String],
) -> String {
    let mut lines = vec![format!(
        "Multi-repository workspace ({topology}, {total_repos} repositories). Pass a repo-relative `path` to `{tool}` to inspect a specific repository."
    )];
    if !sample_repos.is_empty() {
        lines.push(String::from("Discovered repositories:"));
        for repo in sample_repos {
            lines.push(format!("- {repo}"));
        }
        if total_repos > sample_repos.len() {
            let remaining = total_repos.saturating_sub(sample_repos.len());
            lines.push(format!("... and {remaining} more"));
        }
    }
    lines.join("\n")
}

pub(super) fn select_matching_repos(
    topology: &WorkspaceVcsTopology,
    target_rel: &str,
) -> Vec<String> {
    topology
        .repos_under_prefix(target_rel)
        .into_iter()
        .map(|r| r.rel_path.clone())
        .collect()
}

pub(super) fn scope_path_label(target_rel: &str) -> String {
    if target_rel.is_empty() {
        String::from(".")
    } else {
        target_rel.to_owned()
    }
}

pub(super) fn slice_utf8_page(
    text: &str,
    offset_bytes: usize,
    max_bytes: usize,
) -> Result<(String, bool, Option<usize>), GitToolError> {
    if offset_bytes > text.len() {
        return Err(GitToolError::OffsetOutOfRange {
            offset_bytes,
            size_bytes: text.len(),
        });
    }
    let start = ceil_char_boundary(text, offset_bytes);
    let remaining = &text[start..];
    if remaining.len() <= max_bytes {
        return Ok((remaining.to_owned(), false, None));
    }
    let end = floor_char_boundary(remaining, max_bytes);
    if end == 0 {
        return Err(GitToolError::MaxBytesTooSmall {
            max_bytes,
            offset_bytes,
        });
    }
    let next = start.checked_add(end).ok_or(GitToolError::OffsetOverflow)?;
    Ok((remaining[..end].to_owned(), true, Some(next)))
}

fn ceil_char_boundary(text: &str, index: usize) -> usize {
    let mut pos = index.min(text.len());
    while pos < text.len() && !text.is_char_boundary(pos) {
        pos += 1;
    }
    pos
}

fn floor_char_boundary(text: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}
