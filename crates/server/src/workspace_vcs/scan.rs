// SPDX-License-Identifier: AGPL-3.0-only

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::task::{self, JoinSet};

use crate::code_review::git_safety::{open_confined_workspace_chain, resolve_confined_git_repo};
use crate::git_hardening::{
    ConfigInspectTarget, GitExecLimits, HardenedGitExecError, HardeningProfile, MAX_STDERR_BYTES,
    run_hardened_git_command,
};

use super::{multi_repo_git_semaphore, multi_repo_sync_limiter};

pub(crate) const DEFAULT_MAX_SCAN_REPOS: usize = 64;
pub(crate) const PER_REPO_SCAN_TIMEOUT: Duration = Duration::from_secs(2);
pub(crate) const TOTAL_SCAN_BUDGET: Duration = Duration::from_secs(5);
const MAX_SINGLE_REPO_STATUS_BYTES: usize = 64 * 1024;
const MAX_DIRTY_FILES_PER_REPO: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DirtyScanOptions {
    pub(crate) max_repos: usize,
    pub(crate) per_repo_timeout: Duration,
    pub(crate) total_budget: Duration,
    pub(crate) include_untracked: bool,
    pub(crate) stop_on_first_dirty: bool,
}

impl Default for DirtyScanOptions {
    fn default() -> Self {
        Self {
            max_repos: DEFAULT_MAX_SCAN_REPOS,
            per_repo_timeout: PER_REPO_SCAN_TIMEOUT,
            total_budget: TOTAL_SCAN_BUDGET,
            include_untracked: true,
            stop_on_first_dirty: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScanCapReason {
    RepoLimit,
    TimeBudget,
}

impl ScanCapReason {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::RepoLimit => "repo-limit",
            Self::TimeBudget => "time-budget",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DirtyRepoStatus {
    pub(crate) rel_path: String,
    pub(crate) branch_header: Option<String>,
    pub(crate) status_lines: Vec<String>,
    pub(crate) total_dirty_entries: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FailedRepoScan {
    pub(crate) rel_path: String,
    pub(crate) reason: String,
}

enum SingleRepoProbe {
    Clean,
    Dirty(DirtyRepoStatus),
    Failed { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MultiRepoDirtyScan {
    pub(crate) dirty_repos: Vec<DirtyRepoStatus>,
    pub(crate) failed_repos: Vec<FailedRepoScan>,
    pub(crate) scanned_repos: usize,
    pub(crate) total_repos: usize,
    pub(crate) capped: bool,
    pub(crate) cap_reason: Option<ScanCapReason>,
}

pub(crate) async fn scan_dirty_repos_async(
    workspace_root: PathBuf,
    repo_rel_paths: Vec<String>,
    options: DirtyScanOptions,
) -> MultiRepoDirtyScan {
    let total_repos = repo_rel_paths.len();
    let repo_capped = total_repos > options.max_repos;
    let to_scan: Vec<String> = repo_rel_paths.into_iter().take(options.max_repos).collect();
    let deadline = Instant::now() + options.total_budget;
    let root = Arc::new(workspace_root);
    let semaphore = multi_repo_git_semaphore();

    let mut join_set = JoinSet::new();
    let mut hit_time_budget = false;

    for rel_path in to_scan {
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
        let root_clone = Arc::clone(&root);
        drop(join_set.spawn(async move {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout = options
                .per_repo_timeout
                .min(remaining.max(Duration::from_millis(50)));
            let rel_for_task = rel_path.clone();
            let outcome = match task::spawn_blocking(move || {
                let probe = probe_single_repo_status(
                    &root_clone,
                    &rel_for_task,
                    options.include_untracked,
                    timeout,
                );
                drop(permit);
                probe
            })
            .await
            {
                Ok(probe) => probe,
                Err(err) => SingleRepoProbe::Failed {
                    reason: format!("repository status task failed: {err}"),
                },
            };
            (rel_path, outcome)
        }));
    }

    let mut dirty_repos = Vec::new();
    let mut failed_repos = Vec::new();
    let mut scanned_repos = 0_usize;
    while let Some(joined) = join_set.join_next().await {
        if let Ok((rel_path, outcome)) = joined {
            scanned_repos = scanned_repos.saturating_add(1);
            match outcome {
                SingleRepoProbe::Clean => {}
                SingleRepoProbe::Dirty(dirty) => {
                    dirty_repos.push(dirty);
                    if options.stop_on_first_dirty {
                        join_set.abort_all();
                        break;
                    }
                }
                SingleRepoProbe::Failed { reason } => {
                    failed_repos.push(FailedRepoScan { rel_path, reason });
                }
            }
        }
    }

    dirty_repos.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    failed_repos.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    let (capped, cap_reason) = if hit_time_budget {
        (true, Some(ScanCapReason::TimeBudget))
    } else if repo_capped {
        (true, Some(ScanCapReason::RepoLimit))
    } else {
        (false, None)
    };

    MultiRepoDirtyScan {
        dirty_repos,
        failed_repos,
        scanned_repos,
        total_repos,
        capped,
        cap_reason,
    }
}

#[must_use]
pub(crate) fn scan_dirty_repos_sync(
    workspace_root: &Path,
    repo_rel_paths: &[String],
    options: DirtyScanOptions,
) -> MultiRepoDirtyScan {
    let total_repos = repo_rel_paths.len();
    let repo_capped = total_repos > options.max_repos;
    let deadline = Instant::now() + options.total_budget;
    let limiter = multi_repo_sync_limiter();
    let mut dirty_repos = Vec::new();
    let mut failed_repos = Vec::new();
    let mut scanned_repos = 0_usize;
    let mut hit_time_budget = false;

    for rel_path in repo_rel_paths.iter().take(options.max_repos) {
        if Instant::now() >= deadline {
            hit_time_budget = true;
            break;
        }
        let Some(permit) = limiter.acquire_before(deadline) else {
            hit_time_budget = true;
            break;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout = options
            .per_repo_timeout
            .min(remaining.max(Duration::from_millis(50)));
        let outcome =
            probe_single_repo_status(workspace_root, rel_path, options.include_untracked, timeout);
        drop(permit);
        scanned_repos = scanned_repos.saturating_add(1);
        match outcome {
            SingleRepoProbe::Clean => {}
            SingleRepoProbe::Dirty(dirty) => {
                dirty_repos.push(dirty);
                if options.stop_on_first_dirty {
                    break;
                }
            }
            SingleRepoProbe::Failed { reason } => {
                failed_repos.push(FailedRepoScan {
                    rel_path: rel_path.clone(),
                    reason,
                });
            }
        }
    }

    dirty_repos.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    failed_repos.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    let (capped, cap_reason) = if hit_time_budget {
        (true, Some(ScanCapReason::TimeBudget))
    } else if repo_capped {
        (true, Some(ScanCapReason::RepoLimit))
    } else {
        (false, None)
    };

    MultiRepoDirtyScan {
        dirty_repos,
        failed_repos,
        scanned_repos,
        total_repos,
        capped,
        cap_reason,
    }
}

fn probe_single_repo_status(
    workspace_root: &Path,
    rel_path: &str,
    include_untracked: bool,
    timeout: Duration,
) -> SingleRepoProbe {
    let chain = match open_confined_workspace_chain(workspace_root, rel_path) {
        Ok(chain) => chain,
        Err(err) => {
            return SingleRepoProbe::Failed {
                reason: err.to_string(),
            };
        }
    };
    let resolved = match resolve_confined_git_repo(chain, rel_path) {
        Ok(Some(resolved)) => resolved,
        Ok(None) => {
            return SingleRepoProbe::Failed {
                reason: String::from("directory is not a valid Git repository"),
            };
        }
        Err(err) => {
            return SingleRepoProbe::Failed {
                reason: err.to_string(),
            };
        }
    };
    let repo_dir = resolved.git_root_dir.as_path();

    let untracked_flag = if include_untracked {
        "--untracked-files=normal"
    } else {
        "--untracked-files=no"
    };
    let output = match run_hardened_git_command(
        ConfigInspectTarget::WorkTreeDir(repo_dir),
        HardeningProfile::Offline,
        &[("core.quotePath", "false"), ("color.ui", "false")],
        GitExecLimits {
            max_stdout_bytes: MAX_SINGLE_REPO_STATUS_BYTES,
            max_stderr_bytes: MAX_STDERR_BYTES,
            allow_stdout_truncation: true,
            timeout,
        },
        |cmd| {
            let cmd = cmd
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_COMMON_DIR")
                .env_remove("GIT_INDEX_FILE")
                .env_remove("GIT_OBJECT_DIRECTORY")
                .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
            let cmd = if let Some(parent) = repo_dir.parent() {
                cmd.env("GIT_CEILING_DIRECTORIES", parent)
            } else {
                cmd
            };
            cmd.arg("-C").arg(repo_dir).args([
                "status",
                "--porcelain=v1",
                "--branch",
                untracked_flag,
                "--ignore-submodules=all",
            ])
        },
    ) {
        Ok(output) => output,
        Err(err) => {
            return SingleRepoProbe::Failed {
                reason: describe_hardened_git_error(&err),
            };
        }
    };
    if !output.stdout_truncated && !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let reason = if stderr.is_empty() {
            format!("git status exited with {:?}", output.status.code())
        } else {
            stderr
        };
        return SingleRepoProbe::Failed { reason };
    }

    parse_porcelain_probe_output(rel_path, &output.stdout, output.stdout_truncated)
}

fn parse_porcelain_probe_output(
    rel_path: &str,
    stdout: &[u8],
    stdout_truncated: bool,
) -> SingleRepoProbe {
    let text = String::from_utf8_lossy(stdout);
    let mut branch_header = None;
    let mut status_lines = Vec::new();
    let mut total_dirty_entries = 0_usize;

    for line in text.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(header) = trimmed.strip_prefix("## ") {
            branch_header = Some(header.to_owned());
            continue;
        }
        total_dirty_entries = total_dirty_entries.saturating_add(1);
        if status_lines.len() < MAX_DIRTY_FILES_PER_REPO {
            status_lines.push(trimmed.to_owned());
        }
    }

    if total_dirty_entries == 0 && !stdout_truncated {
        return SingleRepoProbe::Clean;
    }

    SingleRepoProbe::Dirty(DirtyRepoStatus {
        rel_path: rel_path.to_owned(),
        branch_header,
        status_lines,
        total_dirty_entries: total_dirty_entries.max(usize::from(stdout_truncated)),
    })
}

fn describe_hardened_git_error(err: &HardenedGitExecError) -> String {
    match err {
        HardenedGitExecError::UnsafeConfigFile { path } => {
            format!("unsafe Git config file {}", path.display())
        }
        HardenedGitExecError::ConfigInspectFailed { stderr, .. } => {
            format!("Git config inspection failed: {}", stderr.trim())
        }
        HardenedGitExecError::DubiousOwnership => {
            String::from("Git repository has dubious ownership")
        }
        HardenedGitExecError::OutputTooLarge => String::from("Git status output exceeded limit"),
        HardenedGitExecError::TimedOut { timeout } => {
            format!("Git status timed out after {}ms", timeout.as_millis())
        }
        HardenedGitExecError::Cancelled => String::from("Git status was cancelled"),
        HardenedGitExecError::Spawn(source) => format!("failed to spawn git: {source}"),
        HardenedGitExecError::ReadOutput(source) => format!("failed to read git output: {source}"),
    }
}
