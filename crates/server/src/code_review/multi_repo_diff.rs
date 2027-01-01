// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::path::Path;

use beamshift_skills::extract_extensions_from_paths;

use crate::workspace_vcs::scan::{DirtyScanOptions, scan_dirty_repos_sync};
use crate::workspace_vcs::{WorkspaceVcsTopology, inspect_workspace_topology_sync};

use super::diff::{
    DiffInspectError, MAX_DIFF_EXCERPT_BYTES, MAX_DIFF_STAT_BYTES, WorkspaceDiffSnapshot,
    check_inside_work_tree, collect_git_diff, collect_repo_paths, collect_status_paths,
};
use super::git_ref::resolve_commit_rev_spec;
use super::git_safety::{
    decode_bounded_text, open_confined_workspace_chain, resolve_confined_git_repo,
};

const MAX_MULTI_REPO_REVIEW_REPOS: usize = 16;
const MAX_REPO_PATHS_PER_REPO: usize = 256;

#[derive(Default)]
struct MultiRepoDiffAcc {
    repo_paths: Vec<String>,
    touched_paths: BTreeSet<String>,
    diff_stat: String,
    diff_excerpt: String,
    truncated: bool,
    omitted_repos: usize,
    inspected_any: bool,
}

pub(super) fn inspect_multi_repo_workspace_diff(
    workspace_root: &Path,
    normalized_subdir: &str,
    validated_base_ref: Option<&str>,
    agents_md: Option<String>,
) -> Result<Option<WorkspaceDiffSnapshot>, DiffInspectError> {
    let topology = inspect_workspace_topology_sync(workspace_root);
    match topology.as_ref() {
        WorkspaceVcsTopology::RepoManifest {
            parse_error: Some(err),
            ..
        } => {
            let notice = format!(
                "[truncated: failed to parse .repo manifest ({err}); repository diffs were omitted]"
            );
            return Ok(Some(WorkspaceDiffSnapshot {
                base_ref: validated_base_ref.map(str::to_owned),
                workspace_subdir: normalized_subdir.to_owned(),
                git_root: String::new(),
                scope_rel_to_git_root: String::new(),
                is_git_repo: true,
                repo_paths: Vec::new(),
                touched_paths: Vec::new(),
                extensions: BTreeSet::new(),
                diff_stat: notice.clone(),
                diff_excerpt: notice,
                diff_truncated: true,
                agents_md,
            }));
        }
        WorkspaceVcsTopology::RepoManifest {
            parse_error: None, ..
        }
        | WorkspaceVcsTopology::MultiGit { .. } => {}
        WorkspaceVcsTopology::SingleGit | WorkspaceVcsTopology::PlainDirectory => {
            return Ok(None);
        }
    }
    let matching_repos: Vec<String> = topology
        .repos_under_prefix(normalized_subdir)
        .into_iter()
        .map(|entry| entry.rel_path.clone())
        .collect();
    if matching_repos.is_empty() {
        return Ok(None);
    }

    let (candidate_repos, scan_truncated, initial_omitted) =
        select_candidate_repos(workspace_root, matching_repos, validated_base_ref);
    let mut acc = MultiRepoDiffAcc {
        truncated: scan_truncated || topology.is_truncated() || initial_omitted > 0,
        omitted_repos: initial_omitted,
        ..MultiRepoDiffAcc::default()
    };

    for rel_path in &candidate_repos {
        inspect_single_multi_repo(workspace_root, rel_path, validated_base_ref, &mut acc);
    }

    if validated_base_ref.is_some() && !acc.inspected_any {
        return Err(DiffInspectError::NotAGitRepo);
    }

    if acc.omitted_repos > 0 || acc.truncated {
        let marker = if acc.omitted_repos > 0 {
            format!(
                "\n[truncated: omitted {} additional or unreadable repositories due to multi-repo inspection limits]\n",
                acc.omitted_repos
            )
        } else {
            String::from("\n[truncated: multi-repo diff output exceeded inspection bounds]\n")
        };
        if !acc.diff_stat.ends_with(&marker) {
            acc.diff_stat.push_str(&marker);
        }
        if !acc.diff_excerpt.ends_with(&marker) {
            acc.diff_excerpt.push_str(&marker);
        }
    }

    let touched_paths: Vec<String> = acc.touched_paths.into_iter().collect();
    let extensions = if touched_paths.is_empty() {
        extract_extensions_from_paths(&acc.repo_paths)
    } else {
        extract_extensions_from_paths(&touched_paths)
    };

    Ok(Some(WorkspaceDiffSnapshot {
        base_ref: validated_base_ref.map(str::to_owned),
        workspace_subdir: normalized_subdir.to_owned(),
        git_root: String::new(),
        scope_rel_to_git_root: String::new(),
        is_git_repo: true,
        repo_paths: acc.repo_paths,
        touched_paths,
        extensions,
        diff_stat: acc.diff_stat,
        diff_excerpt: acc.diff_excerpt,
        diff_truncated: acc.truncated,
        agents_md,
    }))
}

fn select_candidate_repos(
    workspace_root: &Path,
    matching_repos: Vec<String>,
    validated_base_ref: Option<&str>,
) -> (Vec<String>, bool, usize) {
    if validated_base_ref.is_some() {
        let total = matching_repos.len();
        let selected: Vec<String> = matching_repos
            .into_iter()
            .take(MAX_MULTI_REPO_REVIEW_REPOS)
            .collect();
        let omitted = total.saturating_sub(selected.len());
        return (selected, omitted > 0, omitted);
    }
    let scan = scan_dirty_repos_sync(workspace_root, &matching_repos, DirtyScanOptions::default());
    let total_dirty = scan.dirty_repos.len();
    let selected: Vec<String> = scan
        .dirty_repos
        .into_iter()
        .take(MAX_MULTI_REPO_REVIEW_REPOS)
        .map(|dirty| dirty.rel_path)
        .collect();
    let unverified_by_cap = scan.total_repos.saturating_sub(scan.scanned_repos);
    let omitted = total_dirty
        .saturating_sub(selected.len())
        .saturating_add(scan.failed_repos.len())
        .saturating_add(unverified_by_cap);
    let truncated = scan.capped || omitted > 0 || !scan.failed_repos.is_empty();
    (selected, truncated, omitted)
}

fn inspect_single_multi_repo(
    workspace_root: &Path,
    rel_path: &str,
    validated_base_ref: Option<&str>,
    acc: &mut MultiRepoDiffAcc,
) {
    let Ok(chain) = open_confined_workspace_chain(workspace_root, rel_path) else {
        acc.omitted_repos = acc.omitted_repos.saturating_add(1);
        acc.truncated = true;
        return;
    };
    let Ok(Some(resolved)) = resolve_confined_git_repo(chain, rel_path) else {
        acc.omitted_repos = acc.omitted_repos.saturating_add(1);
        acc.truncated = true;
        return;
    };
    let repo_root = resolved.git_root_dir.as_path();
    if !check_inside_work_tree(repo_root).unwrap_or(false) {
        acc.omitted_repos = acc.omitted_repos.saturating_add(1);
        acc.truncated = true;
        return;
    }
    let resolved_ref = match validated_base_ref {
        Some(spec) => {
            if let Ok(val) = resolve_commit_rev_spec(repo_root, spec, true) {
                Some(val)
            } else {
                acc.omitted_repos = acc.omitted_repos.saturating_add(1);
                acc.truncated = true;
                return;
            }
        }
        None => None,
    };
    acc.inspected_any = true;
    if let Ok(paths) = collect_repo_paths(repo_root, ".") {
        if paths.len() > MAX_REPO_PATHS_PER_REPO {
            acc.truncated = true;
        }
        for path in paths.into_iter().take(MAX_REPO_PATHS_PER_REPO) {
            acc.repo_paths.push(format!("{rel_path}/{path}"));
        }
    }
    let include_uncommitted = validated_base_ref.is_none_or(|spec| !spec.contains(".."));
    let (uncommitted, status_trunc) = if include_uncommitted {
        collect_status_paths(repo_root, ".").unwrap_or_default()
    } else {
        (Vec::new(), false)
    };
    let Ok(collected) = collect_git_diff(
        repo_root,
        ".",
        resolved_ref.as_deref(),
        &uncommitted,
        status_trunc,
    ) else {
        acc.omitted_repos = acc.omitted_repos.saturating_add(1);
        acc.truncated = true;
        return;
    };
    acc.truncated |= collected.diff_truncated;
    acc.touched_paths.extend(
        collected
            .touched_paths
            .into_iter()
            .map(|touched| format!("{rel_path}/{touched}")),
    );
    append_repo_section(
        &mut acc.diff_stat,
        rel_path,
        &collected.diff_stat,
        MAX_DIFF_STAT_BYTES,
        &mut acc.truncated,
    );
    append_repo_section(
        &mut acc.diff_excerpt,
        rel_path,
        &collected.diff_excerpt,
        MAX_DIFF_EXCERPT_BYTES,
        &mut acc.truncated,
    );
}

fn append_repo_section(
    buf: &mut String,
    rel_path: &str,
    section: &str,
    max_bytes: usize,
    truncated: &mut bool,
) {
    let trimmed = section.trim();
    if trimmed.is_empty() {
        return;
    }
    let header = format!("=== repo: {rel_path} ===\n");
    let needed = header.len() + trimmed.len() + 2;
    if buf.len() + needed > max_bytes {
        let remaining = max_bytes.saturating_sub(buf.len() + header.len() + 1);
        if remaining > 0 {
            if !buf.is_empty() {
                buf.push('\n');
            }
            buf.push_str(&header);
            let clamped =
                decode_bounded_text(&trimmed.as_bytes()[..remaining.min(trimmed.len())], true);
            buf.push_str(&clamped);
            buf.push('\n');
        }
        *truncated = true;
        return;
    }
    if !buf.is_empty() {
        buf.push('\n');
    }
    buf.push_str(&header);
    buf.push_str(trimmed);
    buf.push('\n');
}
