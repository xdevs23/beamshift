// SPDX-License-Identifier: AGPL-3.0-only

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::task::{self, JoinSet};

use crate::code_review::git_safety::{open_confined_workspace_chain, resolve_confined_git_repo};
use crate::git_hardening::{
    ConfigInspectTarget, GitExecLimits, HardeningProfile, MAX_STDERR_BYTES,
    run_hardened_git_command,
};
use crate::mcp_tools::workspace_scope::{CallerWorkspaceScope, join_rel_paths};
use crate::workspace_vcs::scan::{DirtyScanOptions, scan_dirty_repos_async};
use crate::workspace_vcs::{
    WorkspaceVcsTopology, inspect_workspace_topology_async, multi_repo_git_semaphore,
};

use super::error::GitToolError;
use super::multi_repo_format::{
    build_plain_dir_diff, build_plain_dir_status, format_multi_repo_diff_output,
    format_multi_repo_guidance, format_multi_repo_status_summary, scope_path_label,
    select_matching_repos, slice_utf8_page,
};
use super::schema::{
    GitDiffOutput, GitLogOutput, GitShowOutput, GitStatusOutput, MultiRepoDirtySummary,
};

const SAMPLE_REPOS_LIMIT: usize = 20;
const MAX_MULTI_DIFF_REPOS: usize = 16;
const MAX_PER_REPO_DIFF_BYTES: usize = 32 * 1024;
const PER_REPO_DIFF_TIMEOUT: Duration = Duration::from_secs(2);
const TOTAL_DIFF_BUDGET: Duration = Duration::from_secs(5);

pub(super) struct MultiRepoDiffRequest {
    pub(super) staged: bool,
    pub(super) base_ref: Option<String>,
    pub(super) stat_only: bool,
    pub(super) context_lines: Option<u32>,
    pub(super) offset_bytes: usize,
    pub(super) max_bytes: usize,
}

#[derive(Default)]
pub(super) struct CollectedMultiRepoDiffs {
    pub(super) diffs: Vec<(String, String)>,
    pub(super) omitted_repos: usize,
    pub(super) failed_repos: Vec<String>,
    pub(super) any_repo_diff_truncated: bool,
    pub(super) hit_time_budget: bool,
}

pub(super) async fn handle_non_single_git_status(
    scope: &CallerWorkspaceScope,
    extra_path: &str,
    include_untracked: bool,
    offset_bytes: usize,
    max_bytes: usize,
) -> Result<GitStatusOutput, GitToolError> {
    let topology = inspect_workspace_topology_async(&scope.workspace_root).await;
    let target_rel = join_rel_paths(&scope.confined_subdir, extra_path);

    match topology.as_ref() {
        WorkspaceVcsTopology::SingleGit => Err(GitToolError::NotAGitRepo),
        WorkspaceVcsTopology::PlainDirectory => build_plain_dir_status(
            scope,
            &target_rel,
            topology.kind().as_str(),
            offset_bytes,
            max_bytes,
        ),
        WorkspaceVcsTopology::RepoManifest { .. } | WorkspaceVcsTopology::MultiGit { .. } => {
            let kind_str = topology.kind().as_str();
            let manifest_error = topology.manifest_parse_error().map(str::to_owned);
            let matching_repos = if manifest_error.is_some() {
                Vec::new()
            } else {
                select_matching_repos(&topology, &target_rel)
            };
            let total_repos = matching_repos.len();
            let sample_repos: Vec<String> = matching_repos
                .iter()
                .take(SAMPLE_REPOS_LIMIT)
                .cloned()
                .collect();
            let scan = scan_dirty_repos_async(
                scope.workspace_root.clone(),
                matching_repos,
                DirtyScanOptions {
                    include_untracked,
                    ..DirtyScanOptions::default()
                },
            )
            .await;

            let summary = format_multi_repo_status_summary(
                kind_str,
                &target_rel,
                total_repos,
                &scan,
                &sample_repos,
                manifest_error.as_deref(),
            );
            let failed_repos: Vec<String> = scan
                .failed_repos
                .iter()
                .map(|failed| failed.rel_path.clone())
                .collect();
            let dirty_repos: Vec<MultiRepoDirtySummary> = scan
                .dirty_repos
                .into_iter()
                .map(|dirty| MultiRepoDirtySummary {
                    rel_path: dirty.rel_path,
                    branch: dirty.branch_header,
                    dirty_count: dirty.total_dirty_entries,
                    sample_entries: dirty.status_lines,
                })
                .collect();
            let (output, truncated, next_offset_bytes) =
                slice_utf8_page(&summary, offset_bytes, max_bytes)?;

            Ok(GitStatusOutput {
                workspace_subdir: scope.confined_subdir.clone(),
                git_root: String::new(),
                scope_path: scope_path_label(&target_rel),
                output,
                offset_bytes,
                truncated,
                next_offset_bytes,
                workspace_topology: Some(kind_str),
                total_repos: Some(total_repos),
                scanned_repos: Some(scan.scanned_repos),
                scan_capped: Some(scan.capped),
                manifest_error,
                failed_repos,
                sample_repos,
                dirty_repos,
            })
        }
    }
}

pub(super) async fn handle_non_single_git_diff(
    scope: &CallerWorkspaceScope,
    extra_path: &str,
    req: MultiRepoDiffRequest,
) -> Result<GitDiffOutput, GitToolError> {
    let topology = inspect_workspace_topology_async(&scope.workspace_root).await;
    let target_rel = join_rel_paths(&scope.confined_subdir, extra_path);

    match topology.as_ref() {
        WorkspaceVcsTopology::SingleGit => Err(GitToolError::NotAGitRepo),
        WorkspaceVcsTopology::PlainDirectory => {
            build_plain_dir_diff(scope, &target_rel, topology.kind().as_str(), &req)
        }
        WorkspaceVcsTopology::RepoManifest { .. } | WorkspaceVcsTopology::MultiGit { .. } => {
            let kind_str = topology.kind().as_str();
            let manifest_error = topology.manifest_parse_error().map(str::to_owned);
            let matching_repos = if manifest_error.is_some() {
                Vec::new()
            } else {
                select_matching_repos(&topology, &target_rel)
            };
            let total_repos = matching_repos.len();
            let sample_repos: Vec<String> = matching_repos
                .iter()
                .take(SAMPLE_REPOS_LIMIT)
                .cloned()
                .collect();
            if req.base_ref.is_some() && manifest_error.is_none() {
                return Err(GitToolError::MultiRepoRequiresPath {
                    tool: "git_diff",
                    topology: kind_str,
                    total_repos,
                    sample_repos,
                });
            }

            let scan = scan_dirty_repos_async(
                scope.workspace_root.clone(),
                matching_repos,
                DirtyScanOptions {
                    include_untracked: false,
                    ..DirtyScanOptions::default()
                },
            )
            .await;

            let total_dirty = scan.dirty_repos.len();
            let dirty_paths: Vec<String> = scan
                .dirty_repos
                .iter()
                .take(MAX_MULTI_DIFF_REPOS)
                .map(|item| item.rel_path.clone())
                .collect();
            let capped_before_collect = total_dirty.saturating_sub(dirty_paths.len());
            let mut collected = collect_multi_repo_diffs(
                scope.workspace_root.clone(),
                dirty_paths,
                req.staged,
                req.stat_only,
                req.context_lines,
            )
            .await;
            collected.omitted_repos = collected
                .omitted_repos
                .saturating_add(capped_before_collect);

            let combined = format_multi_repo_diff_output(
                kind_str,
                &target_rel,
                &scan,
                &sample_repos,
                &collected,
                manifest_error.as_deref(),
            );
            let (output, page_truncated, next_offset_bytes) =
                slice_utf8_page(&combined, req.offset_bytes, req.max_bytes)?;
            let total_omitted = collected.omitted_repos;
            let any_truncated = page_truncated
                || scan.capped
                || !scan.failed_repos.is_empty()
                || total_omitted > 0
                || collected.any_repo_diff_truncated
                || collected.hit_time_budget
                || !collected.failed_repos.is_empty();
            Ok(GitDiffOutput {
                workspace_subdir: scope.confined_subdir.clone(),
                git_root: String::new(),
                scope_path: scope_path_label(&target_rel),
                base_ref: None,
                staged: req.staged,
                stat_only: req.stat_only,
                output,
                offset_bytes: req.offset_bytes,
                truncated: any_truncated,
                next_offset_bytes,
                workspace_topology: Some(kind_str),
                total_repos: Some(total_repos),
                scanned_repos: Some(scan.scanned_repos),
                scan_capped: Some(scan.capped),
                omitted_repos: (total_omitted > 0).then_some(total_omitted),
                manifest_error,
                sample_repos,
            })
        }
    }
}

pub(super) async fn handle_non_single_git_log(
    scope: &CallerWorkspaceScope,
    extra_path: &str,
    rev: String,
    limit: Option<u32>,
    offset_bytes: usize,
    max_bytes: usize,
) -> Result<GitLogOutput, GitToolError> {
    let topology = inspect_workspace_topology_async(&scope.workspace_root).await;
    let target_rel = join_rel_paths(&scope.confined_subdir, extra_path);

    if !topology.is_multi_repo() {
        return Err(GitToolError::NotAGitRepo);
    }

    let matching = select_matching_repos(&topology, &target_rel);
    let total_repos = matching.len();
    let sample_repos: Vec<String> = matching.iter().take(SAMPLE_REPOS_LIMIT).cloned().collect();
    let guidance = format_multi_repo_guidance(
        "git_log",
        topology.kind().as_str(),
        total_repos,
        &sample_repos,
    );
    let (output, truncated, next_offset_bytes) =
        slice_utf8_page(&guidance, offset_bytes, max_bytes)?;

    Ok(GitLogOutput {
        workspace_subdir: scope.confined_subdir.clone(),
        git_root: String::new(),
        scope_path: scope_path_label(&target_rel),
        rev,
        limit,
        output,
        offset_bytes,
        truncated,
        next_offset_bytes,
        workspace_topology: Some(topology.kind().as_str()),
        total_repos: Some(total_repos),
        sample_repos,
    })
}

pub(super) async fn handle_non_single_git_show(
    scope: &CallerWorkspaceScope,
    extra_path: &str,
    rev: String,
    stat_only: bool,
    file_content: bool,
    offset_bytes: usize,
    max_bytes: usize,
) -> Result<GitShowOutput, GitToolError> {
    let topology = inspect_workspace_topology_async(&scope.workspace_root).await;
    let target_rel = join_rel_paths(&scope.confined_subdir, extra_path);

    if !topology.is_multi_repo() {
        return Err(GitToolError::NotAGitRepo);
    }

    let matching = select_matching_repos(&topology, &target_rel);
    let total_repos = matching.len();
    let sample_repos: Vec<String> = matching.iter().take(SAMPLE_REPOS_LIMIT).cloned().collect();
    if file_content {
        return Err(GitToolError::MultiRepoRequiresPath {
            tool: "git_show",
            topology: topology.kind().as_str(),
            total_repos,
            sample_repos,
        });
    }

    let guidance = format_multi_repo_guidance(
        "git_show",
        topology.kind().as_str(),
        total_repos,
        &sample_repos,
    );
    let (output, truncated, next_offset_bytes) =
        slice_utf8_page(&guidance, offset_bytes, max_bytes)?;

    Ok(GitShowOutput {
        workspace_subdir: scope.confined_subdir.clone(),
        git_root: String::new(),
        scope_path: scope_path_label(&target_rel),
        rev,
        stat_only,
        file_content,
        output,
        offset_bytes,
        truncated,
        next_offset_bytes,
        workspace_topology: Some(topology.kind().as_str()),
        total_repos: Some(total_repos),
        sample_repos,
    })
}

enum SingleRepoDiffOutcome {
    Empty,
    Diff { text: String, truncated: bool },
    Failed,
}

async fn collect_multi_repo_diffs(
    workspace_root: PathBuf,
    repo_paths: Vec<String>,
    staged: bool,
    stat_only: bool,
    context_lines: Option<u32>,
) -> CollectedMultiRepoDiffs {
    let total_requested = repo_paths.len();
    let root = Arc::new(workspace_root);
    let semaphore = multi_repo_git_semaphore();
    let deadline = Instant::now() + TOTAL_DIFF_BUDGET;
    let mut join_set = JoinSet::new();
    let mut scheduled = 0_usize;
    let mut hit_time_budget = false;

    for rel_path in repo_paths {
        if Instant::now() >= deadline {
            hit_time_budget = true;
            break;
        }
        let Ok(permit) = Arc::clone(semaphore).acquire_owned().await else {
            break;
        };
        if Instant::now() >= deadline {
            drop(permit);
            hit_time_budget = true;
            break;
        }
        scheduled = scheduled.saturating_add(1);
        let root_clone = Arc::clone(&root);
        drop(join_set.spawn(async move {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout = PER_REPO_DIFF_TIMEOUT.min(remaining.max(Duration::from_millis(50)));
            let rel_for_task = rel_path.clone();
            let outcome = task::spawn_blocking(move || {
                let res = run_single_repo_diff(
                    &root_clone,
                    &rel_for_task,
                    staged,
                    stat_only,
                    context_lines,
                    timeout,
                );
                drop(permit);
                res
            })
            .await
            .unwrap_or(SingleRepoDiffOutcome::Failed);
            (rel_path, outcome)
        }));
    }

    let mut out = CollectedMultiRepoDiffs {
        omitted_repos: total_requested.saturating_sub(scheduled),
        hit_time_budget,
        ..CollectedMultiRepoDiffs::default()
    };
    while let Some(joined) = join_set.join_next().await {
        if let Ok((rel_path, outcome)) = joined {
            match outcome {
                SingleRepoDiffOutcome::Empty => {}
                SingleRepoDiffOutcome::Diff { text, truncated } => {
                    out.any_repo_diff_truncated |= truncated;
                    out.diffs.push((rel_path, text));
                }
                SingleRepoDiffOutcome::Failed => {
                    out.failed_repos.push(rel_path);
                }
            }
        }
    }
    out.diffs.sort_by(|left, right| left.0.cmp(&right.0));
    out.failed_repos.sort();
    out
}

fn run_single_repo_diff(
    workspace_root: &Path,
    rel_path: &str,
    staged: bool,
    stat_only: bool,
    context_lines: Option<u32>,
    timeout: Duration,
) -> SingleRepoDiffOutcome {
    let Ok(chain) = open_confined_workspace_chain(workspace_root, rel_path) else {
        return SingleRepoDiffOutcome::Failed;
    };
    let Ok(Some(resolved)) = resolve_confined_git_repo(chain, rel_path) else {
        return SingleRepoDiffOutcome::Failed;
    };
    let repo_dir = resolved.git_root_dir.as_path();
    let context_flag = context_lines.map(|n| format!("-U{n}"));
    let mut args = vec![
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=all",
    ];
    if stat_only {
        args.push("--stat");
    }
    if let Some(flag) = context_flag.as_deref() {
        args.push(flag);
    }
    if staged {
        args.push("--cached");
    }
    let Ok(output) = run_hardened_git_command(
        ConfigInspectTarget::WorkTreeDir(repo_dir),
        HardeningProfile::Offline,
        &[("core.quotePath", "false"), ("color.ui", "false")],
        GitExecLimits {
            max_stdout_bytes: MAX_PER_REPO_DIFF_BYTES,
            max_stderr_bytes: MAX_STDERR_BYTES,
            allow_stdout_truncation: true,
            timeout,
        },
        |cmd| cmd.arg("-C").arg(repo_dir).args(&args),
    ) else {
        return SingleRepoDiffOutcome::Failed;
    };
    if !output.stdout_truncated && !output.status.success() {
        return SingleRepoDiffOutcome::Failed;
    }
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    if text.trim().is_empty() && !output.stdout_truncated {
        return SingleRepoDiffOutcome::Empty;
    }
    if output.stdout_truncated {
        text.push_str(
            "\n[truncated at per-repo byte limit; pass `path` for this repository to paginate full diff]",
        );
    }
    SingleRepoDiffOutcome::Diff {
        text,
        truncated: output.stdout_truncated,
    }
}
