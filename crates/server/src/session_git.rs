// SPDX-License-Identifier: AGPL-3.0-only

mod parse;
mod process;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use beamshift_confined_fs::{ConfinedDir, ConfinedPathError, resolve_existing_path};
use beamshift_contracts::{
    GitChangedFileDto, GitFileDiffResponse, GitFileGroupWire, GitHeadState, GitRepoSnapshot,
    GitRepoStatus, GitStatusResponse, GitSyncAction, GitSyncActionWire, GitSyncResponse,
    WorkspaceVcsTopologyWire,
};
use tracing::warn;

use crate::files_api::{self, RelativeFilePathError};
use crate::git_prompt::GitPromptExecContext;

use parse::{
    NumstatEntry, build_untracked_diff_response, decode_text_or_binary, parse_numstat_z,
    parse_porcelain_v2_z, parse_unified_diff,
};
pub(crate) use process::{
    CappedGitOutput, MAX_SMALL_OUTPUT_BYTES, MAX_STATUS_BYTES, extract_concise_git_error,
    redact_url_credentials, run_git_readonly_raw, summarize_git_error_text,
};
use process::{
    MAX_DIFF_BYTES, is_dubious_ownership_error, run_git_network_checked, run_git_readonly_checked,
    run_git_readonly_stdout_capped,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionGitOperation {
    RevParse,
    RevList,
    Config,
    Status,
    DiffNumstat,
    Diff,
    Remote,
    Fetch,
    Pull,
    Push,
}

impl SessionGitOperation {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RevParse => "rev-parse",
            Self::RevList => "rev-list",
            Self::Config => "config",
            Self::Status => "status",
            Self::DiffNumstat => "diff --numstat",
            Self::Diff => "diff",
            Self::Remote => "remote",
            Self::Fetch => "fetch",
            Self::Pull => "pull",
            Self::Push => "push",
        }
    }
}

impl fmt::Display for SessionGitOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug)]
pub enum SessionGitError {
    NotAGitRepo,
    DubiousOwnership,
    NoRemote,
    AmbiguousPushRemote {
        remotes: Vec<String>,
    },
    NoUpstream {
        action: GitSyncAction,
    },
    DetachedHead {
        action: GitSyncAction,
    },
    UnbornHead,
    SyncAlreadyInFlight,
    InvalidPath,
    InvalidGroup,
    FileNotFound,
    NotUntrackedFile,
    SymlinkRejected,
    NotRegularFile,
    OutputTooLarge {
        operation: SessionGitOperation,
    },
    TimedOut {
        operation: SessionGitOperation,
        timeout: Duration,
    },
    Cancelled {
        operation: SessionGitOperation,
    },
    ReadFile(io::Error),
    SpawnGit {
        operation: SessionGitOperation,
        source: io::Error,
    },
    ReadGitOutput {
        operation: SessionGitOperation,
        source: io::Error,
    },
    GitCommandFailed {
        operation: SessionGitOperation,
        status: Option<i32>,
        stderr: String,
    },
}

impl fmt::Display for SessionGitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotAGitRepo => formatter.write_str("This directory is not a Git repository."),
            Self::DubiousOwnership => formatter.write_str(
                "Git refused to inspect this repository because its directory ownership does not match the current user (safe.directory).",
            ),
            Self::NoRemote => {
                formatter.write_str("No Git remote is configured for this repository.")
            }
            Self::AmbiguousPushRemote { remotes } => {
                let list = remotes.join(", ");
                write!(
                    formatter,
                    "Cannot push without an upstream branch because multiple Git remotes are configured ({list}). Set an upstream branch or add an origin remote first."
                )
            }
            Self::NoUpstream { action } => match action {
                GitSyncAction::Pull => {
                    formatter.write_str("Cannot pull: no upstream branch is configured.")
                }
                GitSyncAction::Push => {
                    formatter.write_str("Cannot push: no upstream branch is configured.")
                }
                GitSyncAction::Fetch => {
                    formatter.write_str("No upstream branch is configured for this repository.")
                }
            },
            Self::DetachedHead { action } => match action {
                GitSyncAction::Pull => formatter
                    .write_str("Cannot pull while HEAD is detached. Check out a branch first."),
                GitSyncAction::Push => formatter
                    .write_str("Cannot push while HEAD is detached. Check out a branch first."),
                GitSyncAction::Fetch => {
                    formatter.write_str("Operation cannot run while HEAD is detached.")
                }
            },
            Self::UnbornHead => {
                formatter.write_str("Cannot push a repository with no commits yet.")
            }
            Self::SyncAlreadyInFlight => formatter
                .write_str("A Git sync operation is already in progress for this repository."),
            Self::InvalidPath => formatter.write_str("Invalid relative repository file path."),
            Self::InvalidGroup => formatter.write_str("Invalid Git file change group."),
            Self::FileNotFound => {
                formatter.write_str("Requested file was not found in repository.")
            }
            Self::NotUntrackedFile => {
                formatter.write_str("Requested path is not an untracked file.")
            }
            Self::SymlinkRejected => {
                formatter.write_str("Refused to inspect symbolic link outside confined repository.")
            }
            Self::NotRegularFile => formatter.write_str("Requested path is not a regular file."),
            Self::OutputTooLarge { operation } => {
                write!(formatter, "git {operation} exceeded output size limit.")
            }
            Self::TimedOut { operation, timeout } => {
                let secs = timeout.as_secs();
                if secs > 0 {
                    write!(formatter, "git {operation} timed out after {secs} seconds.")
                } else {
                    write!(
                        formatter,
                        "git {operation} timed out after {} ms.",
                        timeout.as_millis()
                    )
                }
            }
            Self::Cancelled { operation } => {
                write!(formatter, "Git {operation} was cancelled.")
            }
            Self::ReadFile(source) => write!(formatter, "Failed to read repository file: {source}"),
            Self::SpawnGit { operation, .. } => {
                write!(formatter, "Failed to invoke git {operation}.")
            }
            Self::ReadGitOutput { operation, .. } => {
                write!(formatter, "Failed to read output from git {operation}.")
            }
            Self::GitCommandFailed {
                operation,
                status,
                stderr,
            } => {
                if stderr.is_empty() {
                    match status {
                        Some(code) => {
                            write!(formatter, "git {operation} exited with status {code}.")
                        }
                        None => write!(formatter, "git {operation} terminated by signal."),
                    }
                } else {
                    formatter.write_str(stderr)
                }
            }
        }
    }
}

impl Error for SessionGitError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadFile(source)
            | Self::SpawnGit { source, .. }
            | Self::ReadGitOutput { source, .. } => Some(source),
            Self::NotAGitRepo
            | Self::DubiousOwnership
            | Self::NoRemote
            | Self::AmbiguousPushRemote { .. }
            | Self::NoUpstream { .. }
            | Self::DetachedHead { .. }
            | Self::UnbornHead
            | Self::SyncAlreadyInFlight
            | Self::InvalidPath
            | Self::InvalidGroup
            | Self::FileNotFound
            | Self::NotUntrackedFile
            | Self::SymlinkRejected
            | Self::NotRegularFile
            | Self::OutputTooLarge { .. }
            | Self::TimedOut { .. }
            | Self::Cancelled { .. }
            | Self::GitCommandFailed { .. } => None,
        }
    }
}

#[derive(Default)]
pub struct SessionGitSyncLocks {
    in_flight: Mutex<HashSet<PathBuf>>,
}

pub struct SessionGitSyncGuard {
    locks: Arc<SessionGitSyncLocks>,
    canonical_path: PathBuf,
    released: bool,
}

impl SessionGitSyncLocks {
    pub fn try_acquire(
        self: &Arc<Self>,
        repo_dir: &Path,
    ) -> Result<SessionGitSyncGuard, SessionGitError> {
        let canonical_path = resolve_sync_lock_key(repo_dir)?;
        let mut guard = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !guard.insert(canonical_path.clone()) {
            return Err(SessionGitError::SyncAlreadyInFlight);
        }
        Ok(SessionGitSyncGuard {
            locks: Arc::clone(self),
            canonical_path,
            released: false,
        })
    }

    pub fn with_lock<T>(
        self: &Arc<Self>,
        repo_dir: &Path,
        operation: impl FnOnce() -> Result<T, SessionGitError>,
    ) -> Result<T, SessionGitError> {
        let guard = self.try_acquire(repo_dir)?;
        let result = operation();
        guard.release();
        result
    }
}

pub(crate) fn resolve_sync_lock_key(repo_dir: &Path) -> Result<PathBuf, SessionGitError> {
    let canonical_repo = resolve_existing_path(repo_dir).map_err(SessionGitError::ReadFile)?;
    let output = run_git_readonly_raw(
        &canonical_repo,
        SessionGitOperation::RevParse,
        MAX_SMALL_OUTPUT_BYTES,
        |cmd| cmd.args(["rev-parse", "--git-common-dir"]),
    )?;
    if output.status.success() {
        let raw = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !raw.is_empty() {
            let common_path = Path::new(&raw);
            let joined = if common_path.is_absolute() {
                common_path.to_path_buf()
            } else {
                canonical_repo.join(common_path)
            };
            return resolve_existing_path(&joined).map_err(SessionGitError::ReadFile);
        }
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.code() == Some(128) && is_dubious_ownership_error(&stderr) {
            return Err(SessionGitError::DubiousOwnership);
        }
    }
    Ok(canonical_repo)
}

impl SessionGitSyncGuard {
    pub fn release(mut self) {
        self.unlock();
    }

    fn unlock(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut guard = self
            .locks
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !guard.remove(&self.canonical_path) {
            warn!(
                path = %self.canonical_path.display(),
                "git sync lock entry was already absent on release"
            );
        }
    }
}

impl Drop for SessionGitSyncGuard {
    fn drop(&mut self) {
        self.unlock();
    }
}

pub fn read_status(
    repo_dir: &Path,
    is_primary_worktree: bool,
) -> Result<GitStatusResponse, SessionGitError> {
    let repo = read_repo_status(repo_dir)?;
    let topology = if repo.is_git_repo() {
        WorkspaceVcsTopologyWire::SingleGit
    } else {
        WorkspaceVcsTopologyWire::PlainDirectory
    };
    Ok(GitStatusResponse {
        is_primary_worktree,
        repo,
        topology,
        selected_repo: None,
        repos: Vec::new(),
        repos_truncated: false,
    })
}

pub fn read_repo_status(repo_dir: &Path) -> Result<GitRepoStatus, SessionGitError> {
    if !is_git_worktree_root(repo_dir)? {
        return Ok(GitRepoStatus::NotGitRepo);
    }

    let status_out = run_git_readonly_checked(
        repo_dir,
        SessionGitOperation::Status,
        MAX_STATUS_BYTES,
        |cmd| {
            cmd.args([
                "status",
                "--porcelain=v2",
                "--branch",
                "--untracked-files=all",
                "-z",
            ])
        },
    )?;
    let parsed = parse_porcelain_v2_z(&status_out.stdout);
    let (head, mut conflicts, mut staged, mut unstaged, untracked) = parsed.into_head_state();

    let staged_stats = read_numstat(repo_dir, true)?;
    let unstaged_stats = read_numstat(repo_dir, false)?;

    apply_numstats(&mut staged, &staged_stats);
    apply_numstats(&mut unstaged, &unstaged_stats);
    apply_numstats(&mut conflicts, &unstaged_stats);

    let has_remote = head.upstream().is_some() || repo_has_remote(repo_dir)?;
    let (total_additions, total_deletions) =
        sum_line_stats([conflicts.as_slice(), staged.as_slice(), unstaged.as_slice()]);

    Ok(GitRepoStatus::Repo(GitRepoSnapshot {
        head,
        has_remote,
        conflicts,
        staged,
        unstaged,
        untracked,
        total_additions,
        total_deletions,
    }))
}

pub fn read_file_diff(
    repo_dir: &Path,
    rel_path: &str,
    old_path: Option<&str>,
    group: GitFileGroupWire,
) -> Result<GitFileDiffResponse, SessionGitError> {
    let is_untracked_dir = group == GitFileGroupWire::Untracked && rel_path.ends_with('/');
    let path_to_validate = if is_untracked_dir {
        rel_path.strip_suffix('/').unwrap_or(rel_path)
    } else {
        rel_path
    };
    let segments = validate_relative_path(path_to_validate)?;
    let validated_old = match old_path {
        Some(raw_old) => {
            let old_segments = validate_relative_path(raw_old)?;
            if old_segments.is_empty() {
                return Err(SessionGitError::InvalidPath);
            }
            Some(raw_old)
        }
        None => None,
    };
    if !is_git_worktree_root(repo_dir)? {
        return Err(SessionGitError::NotAGitRepo);
    }

    match group {
        GitFileGroupWire::Untracked => {
            read_untracked_file_diff(repo_dir, rel_path, &segments, is_untracked_dir)
        }
        GitFileGroupWire::Staged => {
            read_tracked_file_diff(repo_dir, rel_path, validated_old, group, true)
        }
        GitFileGroupWire::Unstaged | GitFileGroupWire::Conflict => {
            read_tracked_file_diff(repo_dir, rel_path, None, group, false)
        }
        GitFileGroupWire::Unknown => Err(SessionGitError::InvalidGroup),
    }
}

pub(crate) fn run_sync(
    repo_dir: &Path,
    action: GitSyncAction,
    is_primary_worktree: bool,
    prompt_ctx: Option<&GitPromptExecContext>,
) -> Result<GitSyncResponse, SessionGitError> {
    let before_repo = read_repo_status(repo_dir)?;
    let Some(before) = before_repo.as_repo() else {
        return Err(SessionGitError::NotAGitRepo);
    };
    if !before.has_remote {
        return Err(SessionGitError::NoRemote);
    }

    let before_oid = match action {
        GitSyncAction::Pull => read_head_oid(repo_dir)?,
        GitSyncAction::Fetch | GitSyncAction::Push => None,
    };

    let output = match action {
        GitSyncAction::Fetch => {
            run_git_network_checked(repo_dir, SessionGitOperation::Fetch, prompt_ctx, |cmd| {
                cmd.args(["fetch", "--prune"])
            })?
        }
        GitSyncAction::Pull => {
            match &before.head {
                GitHeadState::Detached { .. } => {
                    return Err(SessionGitError::DetachedHead { action });
                }
                GitHeadState::Unborn { .. }
                | GitHeadState::Unknown
                | GitHeadState::Branch { upstream: None, .. } => {
                    return Err(SessionGitError::NoUpstream { action });
                }
                GitHeadState::Branch {
                    upstream: Some(_), ..
                } => {}
            }
            run_git_network_checked(repo_dir, SessionGitOperation::Pull, prompt_ctx, |cmd| {
                cmd.args(["pull", "--ff-only"])
            })?
        }
        GitSyncAction::Push => match &before.head {
            GitHeadState::Detached { .. } => {
                return Err(SessionGitError::DetachedHead { action });
            }
            GitHeadState::Unborn { .. } => {
                return Err(SessionGitError::UnbornHead);
            }
            GitHeadState::Unknown => {
                return Err(SessionGitError::NoUpstream { action });
            }
            GitHeadState::Branch { name, upstream, .. } => {
                let plan = resolve_push_plan(repo_dir, name, upstream.is_some())?;
                run_git_network_checked(repo_dir, SessionGitOperation::Push, prompt_ctx, |cmd| {
                    if plan.set_upstream {
                        cmd.args(["push", "--set-upstream", "--"])
                            .arg(&plan.remote)
                            .arg(&plan.refspec)
                    } else {
                        cmd.args(["push", "--"])
                            .arg(&plan.remote)
                            .arg(&plan.refspec)
                    }
                })?
            }
        },
    };

    let after_oid = match action {
        GitSyncAction::Pull => read_head_oid(repo_dir)?,
        GitSyncAction::Fetch | GitSyncAction::Push => None,
    };
    let status = read_status(repo_dir, is_primary_worktree)?;
    let (message, detail) = format_sync_summary(
        repo_dir,
        action,
        before,
        status.as_repo(),
        before_oid.as_deref(),
        after_oid.as_deref(),
        &output,
    );

    Ok(GitSyncResponse {
        action: GitSyncActionWire::from(action),
        message,
        detail,
        status,
    })
}

fn format_sync_summary(
    repo_dir: &Path,
    action: GitSyncAction,
    before: &GitRepoSnapshot,
    after: Option<&GitRepoSnapshot>,
    before_oid: Option<&str>,
    after_oid: Option<&str>,
    output: &CappedGitOutput,
) -> (String, Option<String>) {
    match action {
        GitSyncAction::Fetch => format_fetch_summary(after),
        GitSyncAction::Pull => format_pull_summary(repo_dir, before, after, before_oid, after_oid),
        GitSyncAction::Push => format_push_summary(before, after, output),
    }
}

fn format_fetch_summary(after: Option<&GitRepoSnapshot>) -> (String, Option<String>) {
    let Some(snapshot) = after else {
        return (
            String::from("Fetched remote refs"),
            Some(String::from("Remote refs updated.")),
        );
    };
    let title = match snapshot.head.upstream() {
        Some(upstream) => format!("Fetched {upstream}"),
        None => String::from("Fetched remote refs"),
    };
    let detail = if !snapshot.conflicts.is_empty() {
        let count = snapshot.conflicts.len();
        let plural = if count == 1 { "" } else { "s" };
        Some(format!("{count} unresolved merge conflict{plural} remain."))
    } else if let GitHeadState::Detached { short_sha } = &snapshot.head {
        Some(format!(
            "Remote refs updated. HEAD remains detached at {short_sha}."
        ))
    } else if snapshot.head.behind() > 0 {
        let behind = snapshot.head.behind();
        let plural = if behind == 1 { "" } else { "s" };
        Some(format!(
            "Remote has {behind} incoming commit{plural} ready to pull."
        ))
    } else if let Some(upstream) = snapshot.head.upstream() {
        Some(format!("Tracking branch is up to date with {upstream}."))
    } else {
        Some(String::from("Remote refs updated."))
    };
    (title, detail)
}

fn format_pull_summary(
    repo_dir: &Path,
    before: &GitRepoSnapshot,
    after: Option<&GitRepoSnapshot>,
    before_oid: Option<&str>,
    after_oid: Option<&str>,
) -> (String, Option<String>) {
    let upstream = after
        .and_then(|snapshot| snapshot.head.upstream())
        .or_else(|| before.head.upstream())
        .unwrap_or("remote");
    if before_oid == after_oid {
        return (
            String::from("Already up to date"),
            Some(format!("Already up to date with {upstream}.")),
        );
    }
    let pulled = match (before_oid, after_oid) {
        (Some(old), Some(new)) => count_commits_between(repo_dir, old, new)
            .unwrap_or_else(|| u64::from(before.head.behind().max(1))),
        _ => u64::from(before.head.behind().max(1)),
    };
    let plural = if pulled == 1 { "" } else { "s" };
    (
        format!("Pulled {pulled} commit{plural} from {upstream}"),
        Some(String::from("Fast-forwarded cleanly.")),
    )
}

fn format_push_summary(
    before: &GitRepoSnapshot,
    after: Option<&GitRepoSnapshot>,
    output: &CappedGitOutput,
) -> (String, Option<String>) {
    let had_upstream_before = before.head.upstream().is_some();
    let after_upstream = after.and_then(|snapshot| snapshot.head.upstream());
    let upstream = after_upstream.or_else(|| before.head.upstream());
    let configured_upstream = !had_upstream_before && after_upstream.is_some();
    let after_ahead = after.map_or(0, |snapshot| snapshot.head.ahead());
    let pushed = before.head.ahead().saturating_sub(after_ahead);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if pushed == 0 && stderr.contains("Everything up-to-date") {
        let detail = match (configured_upstream, upstream) {
            (true, Some(up)) => {
                format!("Branch is already up to date. Upstream set to {up}.")
            }
            (false, Some(up)) => format!("No local commits ahead of {up}."),
            (_, None) => String::from("Remote branch is already up to date."),
        };
        return (String::from("Everything up to date"), Some(detail));
    }

    let title = if pushed > 0 {
        let plural = if pushed == 1 { "" } else { "s" };
        match upstream {
            Some(up) => format!("Pushed {pushed} commit{plural} to {up}"),
            None => format!("Pushed {pushed} commit{plural} to remote"),
        }
    } else if configured_upstream {
        match upstream {
            Some(up) => format!("Pushed branch to {up}"),
            None => String::from("Pushed branch to remote"),
        }
    } else {
        match upstream {
            Some(up) => format!("Pushed commits to {up}"),
            None => String::from("Pushed commits to remote"),
        }
    };
    let detail = match (configured_upstream, upstream) {
        (true, Some(up)) => format!("Remote branch updated and upstream set to {up}."),
        _ => String::from("Remote branch updated cleanly."),
    };
    (title, Some(detail))
}

fn read_head_oid(repo_dir: &Path) -> Result<Option<String>, SessionGitError> {
    let output = run_git_readonly_raw(
        repo_dir,
        SessionGitOperation::RevParse,
        MAX_SMALL_OUTPUT_BYTES,
        |cmd| cmd.args(["rev-parse", "--verify", "HEAD"]),
    )?;
    if output.status.success() {
        let oid = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        return Ok((!oid.is_empty()).then_some(oid));
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.code() == Some(128) && stderr.contains("Needed a single revision") {
        return Ok(None);
    }
    Err(SessionGitError::GitCommandFailed {
        operation: SessionGitOperation::RevParse,
        status: output.status.code(),
        stderr: extract_concise_git_error(&output),
    })
}

fn count_commits_between(repo_dir: &Path, from_oid: &str, to_oid: &str) -> Option<u64> {
    let range = format!("{from_oid}..{to_oid}");
    let output = run_git_readonly_checked(
        repo_dir,
        SessionGitOperation::RevList,
        MAX_SMALL_OUTPUT_BYTES,
        |cmd| cmd.args(["rev-list", "--count", &range]),
    )
    .ok()?;
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()
}

fn read_git_local_config(repo_dir: &Path, key: &str) -> Result<Option<String>, SessionGitError> {
    let output = run_git_readonly_raw(
        repo_dir,
        SessionGitOperation::Config,
        MAX_SMALL_OUTPUT_BYTES,
        |cmd| cmd.args(["config", "--get", "--", key]),
    )?;
    if output.status.success() {
        let value = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        return Ok((!value.is_empty()).then_some(value));
    }
    if output.status.code() == Some(1) {
        return Ok(None);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.code() == Some(128) && is_dubious_ownership_error(&stderr) {
        return Err(SessionGitError::DubiousOwnership);
    }
    Err(SessionGitError::GitCommandFailed {
        operation: SessionGitOperation::Config,
        status: output.status.code(),
        stderr: extract_concise_git_error(&output),
    })
}

struct PushPlan {
    remote: String,
    refspec: String,
    set_upstream: bool,
}

fn format_merge_dest_ref(merge_ref: String) -> String {
    if merge_ref.starts_with("refs/") {
        merge_ref
    } else {
        format!("refs/heads/{merge_ref}")
    }
}

fn resolve_push_plan(
    repo_dir: &Path,
    branch: &str,
    has_upstream: bool,
) -> Result<PushPlan, SessionGitError> {
    if branch.is_empty() {
        return Err(SessionGitError::NoUpstream {
            action: GitSyncAction::Push,
        });
    }
    let remote_key = format!("branch.{branch}.remote");
    let merge_key = format!("branch.{branch}.merge");
    let configured_remote = read_git_local_config(repo_dir, &remote_key)?;
    let configured_merge = read_git_local_config(repo_dir, &merge_key)?;

    match (configured_remote, configured_merge) {
        (Some(remote), Some(merge_ref)) => {
            let dest_ref = format_merge_dest_ref(merge_ref);
            Ok(PushPlan {
                remote,
                refspec: format!("HEAD:{dest_ref}"),
                set_upstream: false,
            })
        }
        (Some(remote), None) if !has_upstream => Ok(PushPlan {
            remote,
            refspec: format!("refs/heads/{branch}:refs/heads/{branch}"),
            set_upstream: true,
        }),
        (None, None) if !has_upstream => {
            let remote = resolve_push_remote_without_upstream(repo_dir)?;
            Ok(PushPlan {
                remote,
                refspec: format!("refs/heads/{branch}:refs/heads/{branch}"),
                set_upstream: true,
            })
        }
        (Some(_) | None, None) | (None, Some(_)) => Err(SessionGitError::NoUpstream {
            action: GitSyncAction::Push,
        }),
    }
}

fn is_git_worktree_root(repo_dir: &Path) -> Result<bool, SessionGitError> {
    let output = run_git_readonly_raw(
        repo_dir,
        SessionGitOperation::RevParse,
        MAX_SMALL_OUTPUT_BYTES,
        |cmd| cmd.args(["rev-parse", "--is-inside-work-tree", "--show-toplevel"]),
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.code() == Some(128) {
            if is_dubious_ownership_error(&stderr) {
                return Err(SessionGitError::DubiousOwnership);
            }
            let stderr_lower = stderr.to_ascii_lowercase();
            if stderr_lower.contains("not a git repository")
                || stderr_lower.contains("must be run in a work tree")
            {
                return Ok(false);
            }
        }
        return Err(SessionGitError::GitCommandFailed {
            operation: SessionGitOperation::RevParse,
            status: output.status.code(),
            stderr: extract_concise_git_error(&output),
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines();
    let Some(inside) = lines.next().map(str::trim) else {
        return Ok(false);
    };
    let Some(toplevel) = lines.next().map(str::trim) else {
        return Ok(false);
    };
    if inside != "true" || toplevel.is_empty() {
        return Ok(false);
    }
    let resolved_top =
        resolve_existing_path(Path::new(toplevel)).map_err(SessionGitError::ReadFile)?;
    let resolved_repo = resolve_existing_path(repo_dir).map_err(SessionGitError::ReadFile)?;
    Ok(resolved_top == resolved_repo)
}

fn resolve_push_remote_without_upstream(repo_dir: &Path) -> Result<String, SessionGitError> {
    let remotes = list_repo_remotes(repo_dir)?;
    if remotes.iter().any(|name| name == "origin") {
        return Ok(String::from("origin"));
    }
    match remotes.as_slice() {
        [] => Err(SessionGitError::NoRemote),
        [only] => Ok(only.clone()),
        _ => Err(SessionGitError::AmbiguousPushRemote { remotes }),
    }
}

fn list_repo_remotes(repo_dir: &Path) -> Result<Vec<String>, SessionGitError> {
    let output = run_git_readonly_checked(
        repo_dir,
        SessionGitOperation::Remote,
        MAX_SMALL_OUTPUT_BYTES,
        |cmd| cmd.arg("remote"),
    )?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut remotes: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect();
    remotes.sort();
    remotes.dedup();
    Ok(remotes)
}

fn repo_has_remote(repo_dir: &Path) -> Result<bool, SessionGitError> {
    Ok(!list_repo_remotes(repo_dir)?.is_empty())
}

fn read_numstat(
    repo_dir: &Path,
    cached: bool,
) -> Result<HashMap<String, NumstatEntry>, SessionGitError> {
    let output = run_git_readonly_checked(
        repo_dir,
        SessionGitOperation::DiffNumstat,
        MAX_STATUS_BYTES,
        |cmd| {
            let builder = cmd.env("GIT_LITERAL_PATHSPECS", "1").arg("diff");
            let builder = if cached {
                builder.args(["--cached", "-M"])
            } else {
                builder
            };
            builder.args(["--no-ext-diff", "--no-textconv", "--numstat", "-z"])
        },
    )?;
    Ok(parse_numstat_z(&output.stdout))
}

fn apply_numstats(entries: &mut [GitChangedFileDto], stats: &HashMap<String, NumstatEntry>) {
    for entry in entries {
        if let Some(stat) = stats.get(&entry.path) {
            entry.additions = stat.additions;
            entry.deletions = stat.deletions;
            entry.binary = stat.binary;
        }
    }
}

fn sum_line_stats<const N: usize>(groups: [&[GitChangedFileDto]; N]) -> (u64, u64) {
    let mut additions = 0_u64;
    let mut deletions = 0_u64;
    for group in groups {
        for file in group {
            additions = additions.saturating_add(file.additions.unwrap_or(0));
            deletions = deletions.saturating_add(file.deletions.unwrap_or(0));
        }
    }
    (additions, deletions)
}

fn validate_relative_path(raw: &str) -> Result<Vec<&str>, SessionGitError> {
    if raw.is_empty() || raw.starts_with('/') || raw.contains(['\0', '\r', '\n', '\\']) {
        return Err(SessionGitError::InvalidPath);
    }
    let validated = files_api::validate_relative_file_path(raw).map_err(|err| match err {
        RelativeFilePathError::EmptyPath | RelativeFilePathError::InvalidPath => {
            SessionGitError::InvalidPath
        }
    })?;
    let mut segments = Vec::new();
    for segment in raw.split('/') {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.eq_ignore_ascii_case(".git")
        {
            return Err(SessionGitError::InvalidPath);
        }
        segments.push(segment);
    }
    if segments.is_empty() || validated.components().count() != segments.len() {
        return Err(SessionGitError::InvalidPath);
    }
    Ok(segments)
}

fn verify_path_is_untracked(repo_dir: &Path, rel_path: &str) -> Result<(), SessionGitError> {
    let output = run_git_readonly_checked(
        repo_dir,
        SessionGitOperation::Status,
        MAX_SMALL_OUTPUT_BYTES,
        |cmd| {
            cmd.env("GIT_LITERAL_PATHSPECS", "1")
                .args([
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--",
                ])
                .arg(rel_path)
        },
    )?;
    let expected = format!("?? {rel_path}");
    let is_untracked = output
        .stdout
        .split(|byte| *byte == 0)
        .filter(|slice| !slice.is_empty())
        .any(|record| record == expected.as_bytes());
    if is_untracked {
        Ok(())
    } else {
        Err(SessionGitError::NotUntrackedFile)
    }
}

fn read_untracked_file_diff(
    repo_dir: &Path,
    rel_path: &str,
    segments: &[&str],
    is_untracked_dir: bool,
) -> Result<GitFileDiffResponse, SessionGitError> {
    verify_path_is_untracked(repo_dir, rel_path)?;

    let mut current_dir = ConfinedDir::open_nofollow(repo_dir).map_err(map_confined_path_error)?;
    let (leaf, parents) = segments.split_last().ok_or(SessionGitError::InvalidPath)?;
    for segment in parents {
        current_dir = current_dir
            .open_subdir_nofollow(OsStr::new(segment))
            .map_err(map_confined_path_error)?;
    }

    if is_untracked_dir {
        let nested_dir = current_dir
            .open_subdir_nofollow(OsStr::new(leaf))
            .map_err(map_confined_path_error)?;
        drop(nested_dir);
        return Ok(GitFileDiffResponse {
            path: rel_path.to_owned(),
            group: GitFileGroupWire::Untracked,
            is_binary: false,
            truncated: false,
            additions: 0,
            deletions: 0,
            hunks: Vec::new(),
        });
    }

    current_dir
        .verify_regular_file_nofollow(OsStr::new(leaf))
        .map_err(map_confined_path_error)?;
    let file = current_dir
        .open_regular_file_nofollow(OsStr::new(leaf))
        .map_err(SessionGitError::ReadFile)?
        .ok_or(SessionGitError::FileNotFound)?;

    let mut buffer = Vec::new();
    let max_read = u64::try_from(MAX_DIFF_BYTES + 1).unwrap_or(u64::MAX);
    let read_len = file
        .take(max_read)
        .read_to_end(&mut buffer)
        .map_err(SessionGitError::ReadFile)?;
    let byte_truncated = read_len > MAX_DIFF_BYTES;
    if byte_truncated {
        buffer.truncate(MAX_DIFF_BYTES);
    }

    let Some(text) = decode_text_or_binary(&buffer, byte_truncated) else {
        return Ok(GitFileDiffResponse {
            path: rel_path.to_owned(),
            group: GitFileGroupWire::Untracked,
            is_binary: true,
            truncated: byte_truncated,
            additions: 0,
            deletions: 0,
            hunks: Vec::new(),
        });
    };

    Ok(build_untracked_diff_response(
        rel_path,
        text,
        byte_truncated,
    ))
}

fn read_tracked_file_diff(
    repo_dir: &Path,
    rel_path: &str,
    old_path: Option<&str>,
    group: GitFileGroupWire,
    cached: bool,
) -> Result<GitFileDiffResponse, SessionGitError> {
    let (stdout, byte_truncated) = run_git_readonly_stdout_capped(
        repo_dir,
        SessionGitOperation::Diff,
        MAX_DIFF_BYTES,
        |cmd| {
            let builder = cmd.env("GIT_LITERAL_PATHSPECS", "1").arg("diff");
            let builder = if cached {
                builder.arg("--cached")
            } else {
                builder
            };
            let builder = if cached && old_path.is_some() {
                builder.arg("-M")
            } else {
                builder
            };
            let builder = builder.args([
                "--no-ext-diff",
                "--no-textconv",
                "--unified=3",
                "--no-color",
                "--",
            ]);
            match old_path {
                Some(old) if cached => builder.arg(old).arg(rel_path),
                _ => builder.arg(rel_path),
            }
        },
    )?;
    Ok(parse_unified_diff(rel_path, group, &stdout, byte_truncated))
}

fn map_confined_path_error(err: ConfinedPathError) -> SessionGitError {
    match err {
        ConfinedPathError::NotFound => SessionGitError::FileNotFound,
        ConfinedPathError::Symlink | ConfinedPathError::OutsideRoot => {
            SessionGitError::SymlinkRejected
        }
        ConfinedPathError::NotRegular | ConfinedPathError::NotDirectory(_) => {
            SessionGitError::NotRegularFile
        }
        ConfinedPathError::PermissionDenied(source) | ConfinedPathError::Io(source) => {
            SessionGitError::ReadFile(source)
        }
    }
}
