// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};

use beamshift_confined_fs::{ConfinedPathError, ConfinedRoot, resolve_or_keep};
use beamshift_core::project::{Project, ProjectId, ProjectSourceKind};
use beamshift_core::worktree::WorktreeId;
use tracing::warn;
use uuid::Uuid;

use crate::private_files::{self, PreviousAccess};

const REPOS_DIR_NAME: &str = "repos";
const WORKTREES_DIR_NAME: &str = "worktrees";
const DEFAULT_INITIAL_BRANCH: &str = "main";
const EMPTY_TREE_HASH: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const INITIAL_COMMIT_AUTHOR_NAME: &str = "Beamshift";
const INITIAL_COMMIT_AUTHOR_EMAIL: &str = "beamshift@localhost";
const INITIAL_COMMIT_MESSAGE: &str = "Initial commit";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitOperation {
    CheckRefFormat,
    Init,
    CommitTree,
    UpdateRef,
    Clone,
    Config,
    ShowRef,
    ForEachRef,
    RevParse,
    SymbolicRef,
    WorktreeList,
    WorktreeAdd,
    WorktreeRemove,
    WorktreePrune,
    BranchDelete,
    Status,
}

impl GitOperation {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CheckRefFormat => "check-ref-format",
            Self::Init => "init",
            Self::CommitTree => "commit-tree",
            Self::UpdateRef => "update-ref",
            Self::Clone => "clone",
            Self::Config => "config",
            Self::ShowRef => "show-ref",
            Self::ForEachRef => "for-each-ref",
            Self::RevParse => "rev-parse",
            Self::SymbolicRef => "symbolic-ref",
            Self::WorktreeList => "worktree list",
            Self::WorktreeAdd => "worktree add",
            Self::WorktreeRemove => "worktree remove",
            Self::WorktreePrune => "worktree prune",
            Self::BranchDelete => "branch -D",
            Self::Status => "status",
        }
    }
}

impl fmt::Display for GitOperation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GitNetwork {
    Offline,
    CloneRemote,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeGitState {
    pub current_branch: Option<String>,
    pub dirty: bool,
    pub exists: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedWorktree {
    pub path: PathBuf,
    pub branch_created: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GitWorktreeEntry {
    path: PathBuf,
    branch: Option<String>,
    bare: bool,
    locked: bool,
    prunable: bool,
}

#[derive(Debug)]
pub enum GitRepoError {
    EmptyRemoteUrl,
    InvalidRemoteUrl,
    EmptyBranchName,
    InvalidBranchName {
        branch: String,
    },
    BaseBranchNotFound {
        branch: String,
    },
    BranchAlreadyCheckedOut {
        branch: String,
    },
    WorktreeDirty {
        path: PathBuf,
    },
    WorktreeMissing {
        path: PathBuf,
    },
    UntrustedWorktreePath {
        path: PathBuf,
    },
    InvalidIdentifier {
        kind: &'static str,
    },
    NonUtf8Path {
        path: PathBuf,
    },
    PrepareDirectory {
        path: PathBuf,
        source: io::Error,
    },
    SpawnGit {
        operation: GitOperation,
        source: io::Error,
    },
    GitCommandFailed {
        operation: GitOperation,
        status: Option<i32>,
        stderr: String,
    },
}

impl fmt::Display for GitRepoError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyRemoteUrl => formatter.write_str("Git remote URL cannot be empty."),
            Self::InvalidRemoteUrl => formatter.write_str(
                "Git remote URL must use https://, ssh://, or user@host:org/repo without embedded credentials.",
            ),
            Self::EmptyBranchName => formatter.write_str("Branch name cannot be empty."),
            Self::InvalidBranchName { branch } => {
                write!(formatter, "Invalid Git branch name: {branch}.")
            }
            Self::BaseBranchNotFound { branch } => {
                write!(formatter, "Base branch '{branch}' does not exist.")
            }
            Self::BranchAlreadyCheckedOut { branch } => {
                write!(
                    formatter,
                    "Branch '{branch}' is already checked out in another worktree."
                )
            }
            Self::WorktreeDirty { path } => write!(
                formatter,
                "Worktree {} has uncommitted or untracked changes.",
                path.display()
            ),
            Self::WorktreeMissing { path } => {
                write!(formatter, "Worktree {} is missing on disk.", path.display())
            }
            Self::UntrustedWorktreePath { path } => {
                write!(
                    formatter,
                    "Worktree path {} failed managed storage containment validation.",
                    path.display()
                )
            }
            Self::InvalidIdentifier { kind } => write!(formatter, "Invalid {kind}."),
            Self::NonUtf8Path { path } => {
                write!(formatter, "Path is not valid UTF-8: {}.", path.display())
            }
            Self::PrepareDirectory { path, .. } => {
                write!(formatter, "Failed to prepare directory {}.", path.display())
            }
            Self::SpawnGit { operation, .. } => {
                write!(formatter, "Failed to invoke git for {operation}.")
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
                    write!(formatter, "git {operation} failed: {stderr}")
                }
            }
        }
    }
}

impl Error for GitRepoError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PrepareDirectory { source, .. } | Self::SpawnGit { source, .. } => Some(source),
            Self::EmptyRemoteUrl
            | Self::InvalidRemoteUrl
            | Self::EmptyBranchName
            | Self::InvalidBranchName { .. }
            | Self::BaseBranchNotFound { .. }
            | Self::BranchAlreadyCheckedOut { .. }
            | Self::WorktreeDirty { .. }
            | Self::WorktreeMissing { .. }
            | Self::UntrustedWorktreePath { .. }
            | Self::InvalidIdentifier { .. }
            | Self::NonUtf8Path { .. }
            | Self::GitCommandFailed { .. } => None,
        }
    }
}

pub fn managed_storage_dirs(data_dir: &Path) -> [PathBuf; 2] {
    let base = resolve_or_keep(data_dir.to_path_buf());
    let repos = base.join(REPOS_DIR_NAME);
    let worktrees = base.join(WORKTREES_DIR_NAME);
    [resolve_or_keep(repos), resolve_or_keep(worktrees)]
}

pub fn validate_remote_url(raw: &str) -> Result<String, GitRepoError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(GitRepoError::EmptyRemoteUrl);
    }
    if trimmed.starts_with('-')
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(GitRepoError::InvalidRemoteUrl);
    }
    if is_allowed_https_url(trimmed) || is_allowed_ssh_url(trimmed) || is_scp_remote_url(trimmed) {
        return Ok(trimmed.to_owned());
    }
    Err(GitRepoError::InvalidRemoteUrl)
}

pub fn validate_branch_name(raw: &str) -> Result<String, GitRepoError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(GitRepoError::EmptyBranchName);
    }
    if trimmed.starts_with('-')
        || trimmed.contains("..")
        || trimmed
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(GitRepoError::InvalidBranchName {
            branch: trimmed.to_owned(),
        });
    }
    let output = run_git_raw(GitOperation::CheckRefFormat, GitNetwork::Offline, |cmd| {
        cmd.args(["check-ref-format", "--branch", trimmed])
    })?;
    if !output.status.success() {
        return Err(GitRepoError::InvalidBranchName {
            branch: trimmed.to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

pub fn resolve_initial_branch(raw: Option<&str>) -> Result<String, GitRepoError> {
    match raw.map(str::trim).filter(|value| !value.is_empty()) {
        Some(branch) => validate_branch_name(branch),
        None => Ok(DEFAULT_INITIAL_BRANCH.to_owned()),
    }
}

pub fn generate_session_branch() -> String {
    let [b0, b1, b2, b3, ..] = *Uuid::new_v4().as_bytes();
    format!("session/{b0:02x}{b1:02x}{b2:02x}{b3:02x}")
}

pub fn path_to_utf8(path: &Path) -> Result<String, GitRepoError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| GitRepoError::NonUtf8Path {
            path: path.to_path_buf(),
        })
}

pub fn init_bare_repo(
    data_dir: &Path,
    project_id: &ProjectId,
    default_branch: &str,
) -> Result<PathBuf, GitRepoError> {
    validate_single_segment(project_id.as_str(), "project identifier")?;
    let branch = validate_branch_name(default_branch)?;
    let repos_dir = prepare_private_subdir(data_dir, REPOS_DIR_NAME)?;
    let bare_path = repos_dir.join(format!("{}.git", project_id.as_str()));

    if let Err(err) = init_and_seed_bare_repo(&bare_path, &branch) {
        cleanup_dir_best_effort(&bare_path);
        return Err(err);
    }
    Ok(resolve_or_keep(bare_path))
}

fn init_and_seed_bare_repo(bare_path: &Path, branch: &str) -> Result<(), GitRepoError> {
    run_git_checked(GitOperation::Init, GitNetwork::Offline, |cmd| {
        cmd.arg("init")
            .arg("--bare")
            .arg(format!("--initial-branch={branch}"))
            .arg("--")
            .arg(bare_path)
    })?;

    let commit_output =
        run_git_output_checked(GitOperation::CommitTree, GitNetwork::Offline, |cmd| {
            cmd.env("GIT_AUTHOR_NAME", INITIAL_COMMIT_AUTHOR_NAME)
                .env("GIT_AUTHOR_EMAIL", INITIAL_COMMIT_AUTHOR_EMAIL)
                .env("GIT_COMMITTER_NAME", INITIAL_COMMIT_AUTHOR_NAME)
                .env("GIT_COMMITTER_EMAIL", INITIAL_COMMIT_AUTHOR_EMAIL)
                .arg("--git-dir")
                .arg(bare_path)
                .args(["commit-tree", EMPTY_TREE_HASH, "-m", INITIAL_COMMIT_MESSAGE])
        })?;
    let Some(commit_oid) = non_empty_trimmed_stdout(&commit_output.stdout) else {
        return Err(GitRepoError::GitCommandFailed {
            operation: GitOperation::CommitTree,
            status: commit_output.status.code(),
            stderr: String::from("commit-tree produced an empty object identifier"),
        });
    };

    let ref_name = format!("refs/heads/{branch}");
    run_git_checked(GitOperation::UpdateRef, GitNetwork::Offline, |cmd| {
        cmd.arg("--git-dir")
            .arg(bare_path)
            .args(["update-ref", &ref_name, &commit_oid])
    })
}

pub fn clone_bare_repo(
    data_dir: &Path,
    project_id: &ProjectId,
    remote_url: &str,
) -> Result<PathBuf, GitRepoError> {
    validate_single_segment(project_id.as_str(), "project identifier")?;
    let remote = validate_remote_url(remote_url)?;
    let repos_dir = prepare_private_subdir(data_dir, REPOS_DIR_NAME)?;
    let bare_path = repos_dir.join(format!("{}.git", project_id.as_str()));

    let clone_outcome = run_git_checked(GitOperation::Clone, GitNetwork::CloneRemote, |cmd| {
        cmd.arg("clone")
            .arg("--bare")
            .arg("--")
            .arg(&remote)
            .arg(&bare_path)
    });
    if let Err(err) = clone_outcome {
        cleanup_dir_best_effort(&bare_path);
        return Err(err);
    }

    let config_outcome = run_git_checked(GitOperation::Config, GitNetwork::Offline, |cmd| {
        cmd.arg("--git-dir").arg(&bare_path).args([
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ])
    });
    if let Err(err) = config_outcome {
        cleanup_dir_best_effort(&bare_path);
        return Err(err);
    }

    Ok(resolve_or_keep(bare_path))
}

pub fn read_default_branch(bare_repo: &Path) -> Result<String, GitRepoError> {
    let symbolic = run_git_raw(GitOperation::SymbolicRef, GitNetwork::Offline, |cmd| {
        cmd.arg("--git-dir")
            .arg(bare_repo)
            .args(["symbolic-ref", "--short", "HEAD"])
    })?;
    let head_branch = if symbolic.status.success() {
        non_empty_trimmed_stdout(&symbolic.stdout)
    } else {
        None
    };

    if let Some(branch) = head_branch.as_deref()
        && branch_exists(bare_repo, branch)?
    {
        return validate_branch_name(branch);
    }

    let local_branches = list_local_branch_names(bare_repo)?;
    if let Some(preferred) = local_branches
        .iter()
        .find(|name| name.as_str() == DEFAULT_INITIAL_BRANCH)
        .or_else(|| local_branches.iter().find(|name| name.as_str() == "master"))
        .or_else(|| local_branches.first())
    {
        return validate_branch_name(preferred);
    }

    match head_branch.as_deref() {
        Some(branch) => validate_branch_name(branch),
        None => Ok(DEFAULT_INITIAL_BRANCH.to_owned()),
    }
}

pub fn resolve_project_git_repo(project: &Project) -> Option<PathBuf> {
    match project.source_kind {
        ProjectSourceKind::ManagedGit => Some(PathBuf::from(&project.root_path)),
        ProjectSourceKind::Local => resolve_local_git_common_dir(Path::new(&project.root_path)),
    }
}

pub fn resolve_local_git_common_dir(root_path: &Path) -> Option<PathBuf> {
    if root_path.as_os_str().is_empty() || !root_path.is_dir() {
        return None;
    }
    let inside = run_git_raw(GitOperation::RevParse, GitNetwork::Offline, |cmd| {
        cmd.arg("-C")
            .arg(root_path)
            .args(["rev-parse", "--is-inside-work-tree"])
    })
    .ok()?;
    if !inside.status.success()
        || non_empty_trimmed_stdout(&inside.stdout).as_deref() != Some("true")
    {
        return None;
    }
    let common = run_git_raw(GitOperation::RevParse, GitNetwork::Offline, |cmd| {
        cmd.arg("-C")
            .arg(root_path)
            .args(["rev-parse", "--git-common-dir"])
    })
    .ok()?;
    if !common.status.success() {
        return None;
    }
    let raw = non_empty_trimmed_stdout(&common.stdout)?;
    let candidate = PathBuf::from(&raw);
    let joined = if candidate.is_absolute() {
        candidate
    } else {
        root_path.join(candidate)
    };
    let resolved = fs::canonicalize(&joined).unwrap_or_else(|_| resolve_or_keep(joined));
    resolved.is_dir().then_some(resolved)
}

pub fn list_branches(git_repo: &Path) -> Result<Vec<String>, GitRepoError> {
    list_local_branch_names(git_repo)
}

pub fn branch_is_checked_out(git_repo: &Path, branch: &str) -> Result<bool, GitRepoError> {
    let valid = validate_branch_name(branch)?;
    is_branch_checked_out(git_repo, &valid)
}

pub fn branch_ref_exists(git_repo: &Path, branch: &str) -> Result<bool, GitRepoError> {
    let valid = validate_branch_name(branch)?;
    branch_exists(git_repo, &valid)
}

pub fn create_worktree(
    data_dir: &Path,
    bare_repo: &Path,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    branch: &str,
) -> Result<CreatedWorktree, GitRepoError> {
    create_worktree_from_base(data_dir, bare_repo, project_id, worktree_id, branch, None)
}

pub fn create_worktree_from_base(
    data_dir: &Path,
    bare_repo: &Path,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    branch: &str,
    base_branch: Option<&str>,
) -> Result<CreatedWorktree, GitRepoError> {
    validate_single_segment(project_id.as_str(), "project identifier")?;
    validate_single_segment(worktree_id.as_str(), "worktree identifier")?;
    let valid_branch = validate_branch_name(branch)?;
    let valid_base = match base_branch.map(str::trim).filter(|value| !value.is_empty()) {
        Some(base) => {
            let valid = validate_branch_name(base)?;
            if !branch_exists(bare_repo, &valid)? {
                return Err(GitRepoError::BaseBranchNotFound { branch: valid });
            }
            Some(valid)
        }
        None => None,
    };

    let worktrees_root = prepare_private_subdir(data_dir, WORKTREES_DIR_NAME)?;
    let project_worktrees_dir = prepare_private_subdir(&worktrees_root, project_id.as_str())?;
    let wt_path = project_worktrees_dir.join(worktree_id.as_str());

    add_worktree_at_path(bare_repo, &wt_path, &valid_branch, valid_base.as_deref())
}

pub fn recreate_worktree(
    data_dir: &Path,
    bare_repo: &Path,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    expected_path: &Path,
    branch: &str,
) -> Result<CreatedWorktree, GitRepoError> {
    validate_single_segment(project_id.as_str(), "project identifier")?;
    validate_single_segment(worktree_id.as_str(), "worktree identifier")?;
    let valid_branch = validate_branch_name(branch)?;

    let worktrees_root = prepare_private_subdir(data_dir, WORKTREES_DIR_NAME)?;
    let project_worktrees_dir = prepare_private_subdir(&worktrees_root, project_id.as_str())?;
    let managed_path = resolve_or_keep(project_worktrees_dir.join(worktree_id.as_str()));
    if resolve_or_keep(expected_path.to_path_buf()) != managed_path {
        return Err(GitRepoError::UntrustedWorktreePath {
            path: expected_path.to_path_buf(),
        });
    }
    match fs::symlink_metadata(&managed_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Ok(_) | Err(_) => {
            return Err(GitRepoError::UntrustedWorktreePath { path: managed_path });
        }
    }

    add_worktree_at_path(bare_repo, &managed_path, &valid_branch, None)
}

fn add_worktree_at_path(
    bare_repo: &Path,
    wt_path: &Path,
    valid_branch: &str,
    base_branch: Option<&str>,
) -> Result<CreatedWorktree, GitRepoError> {
    prune_worktrees_best_effort(bare_repo);
    let branch_existed = branch_exists(bare_repo, valid_branch)?;
    let outcome = if branch_existed {
        if is_branch_checked_out(bare_repo, valid_branch)? {
            return Err(GitRepoError::BranchAlreadyCheckedOut {
                branch: valid_branch.to_owned(),
            });
        }
        run_git_checked(GitOperation::WorktreeAdd, GitNetwork::Offline, |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["worktree", "add", "--"])
                .arg(wt_path)
                .arg(valid_branch)
        })
    } else if let Some(base) = base_branch {
        let base_ref = format!("refs/heads/{base}");
        run_git_checked(GitOperation::WorktreeAdd, GitNetwork::Offline, |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["worktree", "add", "-b", valid_branch, "--"])
                .arg(wt_path)
                .arg(&base_ref)
        })
    } else if has_head_commit(bare_repo)? {
        run_git_checked(GitOperation::WorktreeAdd, GitNetwork::Offline, |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["worktree", "add", "-b", valid_branch, "--"])
                .arg(wt_path)
                .arg("HEAD")
        })
    } else {
        run_git_checked(GitOperation::WorktreeAdd, GitNetwork::Offline, |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["worktree", "add", "--orphan", "-b", valid_branch, "--"])
                .arg(wt_path)
        })
    };

    if let Err(err) = outcome {
        cleanup_dir_best_effort(wt_path);
        prune_worktrees_best_effort(bare_repo);
        return Err(err);
    }

    Ok(CreatedWorktree {
        path: resolve_or_keep(wt_path.to_path_buf()),
        branch_created: !branch_existed,
    })
}

pub fn inspect_worktree(
    bare_repo: &Path,
    worktree_id: &WorktreeId,
    wt_path: &Path,
) -> WorktreeGitState {
    let exists = fs::symlink_metadata(wt_path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir());
    if !exists {
        return WorktreeGitState {
            current_branch: None,
            dirty: true,
            exists: false,
        };
    }

    let wt_git_dir = match resolve_trusted_worktree_git_dir(bare_repo, worktree_id) {
        Ok(dir) => dir,
        Err(err) => {
            warn!(
                worktree_id = %worktree_id,
                %err,
                "could not resolve trusted worktree gitdir; treating worktree as dirty"
            );
            return WorktreeGitState {
                current_branch: None,
                dirty: true,
                exists: true,
            };
        }
    };

    let current_branch = read_worktree_branch(&wt_git_dir);
    let dirty = match run_git_raw(GitOperation::Status, GitNetwork::Offline, |cmd| {
        cmd.arg("--git-dir")
            .arg(&wt_git_dir)
            .arg("--work-tree")
            .arg(wt_path)
            .args(["status", "--porcelain"])
    }) {
        Ok(output) if output.status.success() => !output.stdout.is_empty(),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!(
                worktree_id = %worktree_id,
                status = ?output.status.code(),
                stderr = %stderr.trim(),
                "git status failed while inspecting worktree; treating as dirty"
            );
            true
        }
        Err(err) => {
            warn!(
                worktree_id = %worktree_id,
                %err,
                "failed to run git status while inspecting worktree; treating as dirty"
            );
            true
        }
    };

    WorktreeGitState {
        current_branch,
        dirty,
        exists: true,
    }
}

pub fn remove_worktree(
    data_dir: &Path,
    bare_repo: &Path,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    wt_path: &Path,
    force: bool,
) -> Result<(), GitRepoError> {
    validate_single_segment(project_id.as_str(), "project identifier")?;
    validate_single_segment(worktree_id.as_str(), "worktree identifier")?;

    match fs::symlink_metadata(wt_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(GitRepoError::UntrustedWorktreePath {
                    path: wt_path.to_path_buf(),
                });
            }
            let canonical_wt =
                resolve_trusted_worktree_path(data_dir, project_id, worktree_id, wt_path)?;
            if !force {
                let wt_git_dir = resolve_trusted_worktree_git_dir(bare_repo, worktree_id)?;
                let status_output =
                    run_git_output_checked(GitOperation::Status, GitNetwork::Offline, |cmd| {
                        cmd.arg("--git-dir")
                            .arg(&wt_git_dir)
                            .arg("--work-tree")
                            .arg(&canonical_wt)
                            .args(["status", "--porcelain"])
                    })?;
                if !status_output.stdout.is_empty() {
                    return Err(GitRepoError::WorktreeDirty { path: canonical_wt });
                }
            }
            run_git_checked(GitOperation::WorktreeRemove, GitNetwork::Offline, |cmd| {
                let builder = cmd
                    .arg("--git-dir")
                    .arg(bare_repo)
                    .args(["worktree", "remove"]);
                let builder = if force {
                    builder.arg("--force")
                } else {
                    builder
                };
                builder.arg("--").arg(&canonical_wt)
            })?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if !force {
                return Err(GitRepoError::WorktreeMissing {
                    path: wt_path.to_path_buf(),
                });
            }
        }
        Err(_) => {
            return Err(GitRepoError::UntrustedWorktreePath {
                path: wt_path.to_path_buf(),
            });
        }
    }

    if bare_repo.exists() {
        run_git_checked(GitOperation::WorktreePrune, GitNetwork::Offline, |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["worktree", "prune"])
        })?;
    }
    Ok(())
}

pub fn delete_branch(bare_repo: &Path, branch: &str) -> Result<(), GitRepoError> {
    let valid_branch = validate_branch_name(branch)?;
    if !bare_repo.exists() || !branch_exists(bare_repo, &valid_branch)? {
        return Ok(());
    }
    run_git_checked(GitOperation::BranchDelete, GitNetwork::Offline, |cmd| {
        cmd.arg("--git-dir")
            .arg(bare_repo)
            .args(["branch", "-D", "--", &valid_branch])
    })
}

pub fn remove_local_project_worktrees(
    data_dir: &Path,
    project_id: &ProjectId,
    git_repo: Option<&Path>,
) {
    if validate_single_segment(project_id.as_str(), "project identifier").is_err() {
        warn!(
            %project_id,
            "refused to remove local project worktrees directory with invalid project identifier"
        );
        return;
    }

    let worktrees_root = data_dir.join(WORKTREES_DIR_NAME);
    if let Ok(wt_root) = ConfinedRoot::open(&worktrees_root) {
        let expected_wt_dir = wt_root.as_path().join(project_id.as_str());
        if wt_root
            .resolve_dir_nofollow(Path::new(project_id.as_str()))
            .is_ok_and(|resolved| resolved == expected_wt_dir)
            && let Err(err) = fs::remove_dir_all(&expected_wt_dir)
        {
            warn!(
                path = %expected_wt_dir.display(),
                %err,
                "failed to remove local project worktrees directory"
            );
        }
    }
    if let Some(repo) = git_repo {
        prune_worktrees_best_effort(repo);
    }
}

pub fn remove_managed_project_dirs(data_dir: &Path, project_id: &ProjectId, stored_root: &Path) {
    if validate_single_segment(project_id.as_str(), "project identifier").is_err() {
        warn!(
            %project_id,
            "refused to remove managed project directories with invalid project identifier"
        );
        return;
    }

    let worktrees_root = data_dir.join(WORKTREES_DIR_NAME);
    if let Ok(wt_root) = ConfinedRoot::open(&worktrees_root) {
        let expected_wt_dir = wt_root.as_path().join(project_id.as_str());
        if wt_root
            .resolve_dir_nofollow(Path::new(project_id.as_str()))
            .is_ok_and(|resolved| resolved == expected_wt_dir)
            && let Err(err) = fs::remove_dir_all(&expected_wt_dir)
        {
            warn!(
                path = %expected_wt_dir.display(),
                %err,
                "failed to remove managed project worktrees directory"
            );
        }
    }

    let repos_root = data_dir.join(REPOS_DIR_NAME);
    let Ok(repos_root) = ConfinedRoot::open(&repos_root) else {
        return;
    };
    let expected_repo = repos_root
        .as_path()
        .join(format!("{}.git", project_id.as_str()));
    let canonical_stored_root = match repos_root.resolve_absolute_dir_nofollow(stored_root) {
        Ok(path) => path,
        Err(ConfinedPathError::Symlink | ConfinedPathError::NotDirectory(_)) => {
            warn!(
                path = %stored_root.display(),
                "refused to remove managed bare repository that is not a real directory"
            );
            return;
        }
        Err(ConfinedPathError::OutsideRoot) => {
            warn!(
                %project_id,
                stored = %stored_root.display(),
                expected = %expected_repo.display(),
                "refused to remove bare repository outside managed repos directory"
            );
            return;
        }
        Err(ConfinedPathError::NotFound | ConfinedPathError::NotRegular) => return,
        Err(ConfinedPathError::PermissionDenied(err) | ConfinedPathError::Io(err)) => {
            warn!(
                %project_id,
                path = %stored_root.display(),
                %err,
                "failed to inspect managed bare repository before removal"
            );
            return;
        }
    };
    if canonical_stored_root != expected_repo {
        warn!(
            %project_id,
            stored = %canonical_stored_root.display(),
            expected = %expected_repo.display(),
            "refused to remove bare repository outside managed repos directory"
        );
        return;
    }
    if let Err(err) = fs::remove_dir_all(&canonical_stored_root) {
        warn!(
            path = %canonical_stored_root.display(),
            %err,
            "failed to remove managed bare repository"
        );
    }
}

fn is_allowed_https_url(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let Some(remainder) = lower
        .starts_with("https://")
        .then(|| &value["https://".len()..])
    else {
        return false;
    };
    if remainder.is_empty() || remainder.starts_with('/') || remainder.contains('@') {
        return false;
    }
    let authority = authority_prefix(remainder);
    is_valid_host_port(authority)
}

fn is_allowed_ssh_url(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    let Some(remainder) = lower
        .starts_with("ssh://")
        .then(|| &value["ssh://".len()..])
    else {
        return false;
    };
    if remainder.is_empty() || remainder.starts_with('/') {
        return false;
    }
    let authority = authority_prefix(remainder);
    if authority.is_empty() {
        return false;
    }
    if let Some((userinfo, host_port)) = authority.split_once('@') {
        if userinfo.is_empty() || userinfo.contains([':', '@', '\\']) || host_port.contains('@') {
            return false;
        }
        is_valid_host_port(host_port)
    } else {
        is_valid_host_port(authority)
    }
}

fn authority_prefix(remainder: &str) -> &str {
    remainder.split(['/', '?', '#', '\\']).next().unwrap_or("")
}

fn is_valid_host_port(authority: &str) -> bool {
    !authority.is_empty()
        && !authority.starts_with('-')
        && !authority.starts_with(':')
        && !authority.contains(['@', '\\'])
}

fn is_scp_remote_url(value: &str) -> bool {
    if value.contains("://") {
        return false;
    }
    let Some((user_host, repo_path)) = value.split_once(':') else {
        return false;
    };
    let Some((user, host)) = user_host.split_once('@') else {
        return false;
    };
    !user.is_empty()
        && !host.is_empty()
        && !repo_path.is_empty()
        && !user.starts_with('-')
        && !host.starts_with('-')
        && !repo_path.starts_with('-')
        && !user.contains(['/', '\\', '@', ':', '?', '#'])
        && !host.contains(['/', '\\', '@', ':', '?', '#'])
}

fn resolve_trusted_worktree_git_dir(
    bare_repo: &Path,
    worktree_id: &WorktreeId,
) -> Result<PathBuf, GitRepoError> {
    validate_single_segment(worktree_id.as_str(), "worktree identifier")?;
    let worktrees_meta_dir = bare_repo.join(WORKTREES_DIR_NAME);
    let meta_root = ConfinedRoot::open_nofollow(&worktrees_meta_dir).map_err(|_| {
        GitRepoError::UntrustedWorktreePath {
            path: worktrees_meta_dir.clone(),
        }
    })?;
    let candidate = meta_root.as_path().join(worktree_id.as_str());
    let canonical_candidate = meta_root
        .resolve_dir_nofollow(Path::new(worktree_id.as_str()))
        .map_err(|_| GitRepoError::UntrustedWorktreePath {
            path: candidate.clone(),
        })?;
    if canonical_candidate != candidate {
        return Err(GitRepoError::UntrustedWorktreePath {
            path: canonical_candidate,
        });
    }
    Ok(canonical_candidate)
}

pub(crate) fn resolve_trusted_worktree_path(
    data_dir: &Path,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    wt_path: &Path,
) -> Result<PathBuf, GitRepoError> {
    let worktrees_root = data_dir.join(WORKTREES_DIR_NAME);
    let wt_root =
        ConfinedRoot::open(&worktrees_root).map_err(|_| GitRepoError::UntrustedWorktreePath {
            path: wt_path.to_path_buf(),
        })?;
    let expected_project_wt = wt_root.as_path().join(project_id.as_str());
    let canonical_project_wt = wt_root
        .resolve_dir_nofollow(Path::new(project_id.as_str()))
        .map_err(|_| GitRepoError::UntrustedWorktreePath {
            path: wt_path.to_path_buf(),
        })?;
    if canonical_project_wt != expected_project_wt {
        return Err(GitRepoError::UntrustedWorktreePath {
            path: wt_path.to_path_buf(),
        });
    }
    let project_wt_root = ConfinedRoot::open_nofollow(&canonical_project_wt).map_err(|_| {
        GitRepoError::UntrustedWorktreePath {
            path: wt_path.to_path_buf(),
        }
    })?;
    let expected_wt = project_wt_root.as_path().join(worktree_id.as_str());
    let canonical_wt = project_wt_root
        .resolve_absolute_dir_nofollow(wt_path)
        .map_err(|_| GitRepoError::UntrustedWorktreePath {
            path: wt_path.to_path_buf(),
        })?;
    if canonical_wt != expected_wt {
        return Err(GitRepoError::UntrustedWorktreePath { path: canonical_wt });
    }
    Ok(canonical_wt)
}

fn validate_single_segment(value: &str, kind: &'static str) -> Result<(), GitRepoError> {
    if value.is_empty() || value.starts_with('-') {
        return Err(GitRepoError::InvalidIdentifier { kind });
    }
    let mut components = Path::new(value).components();
    let valid = matches!(components.next(), Some(Component::Normal(_)))
        && components.next().is_none()
        && !value.contains(['/', '\\', '\0']);
    if !valid {
        return Err(GitRepoError::InvalidIdentifier { kind });
    }
    Ok(())
}

fn prepare_private_subdir(parent: &Path, name: &str) -> Result<PathBuf, GitRepoError> {
    let dir = parent.join(name);
    match private_files::create_private_dir(&dir) {
        Ok(PreviousAccess::OwnerOnly) => Ok(dir),
        Ok(PreviousAccess::Shared { mode }) => {
            warn!(
                path = %dir.display(),
                previous_mode = format_args!("{mode:o}"),
                "other accounts had access to a managed Git directory, which is now restricted to its owner"
            );
            Ok(dir)
        }
        Err(source) => Err(GitRepoError::PrepareDirectory { path: dir, source }),
    }
}

fn branch_exists(bare_repo: &Path, branch: &str) -> Result<bool, GitRepoError> {
    let ref_name = format!("refs/heads/{branch}");
    let output = run_git_raw(GitOperation::ShowRef, GitNetwork::Offline, |cmd| {
        cmd.arg("--git-dir")
            .arg(bare_repo)
            .args(["show-ref", "--verify", "--quiet", &ref_name])
    })?;
    Ok(output.status.success())
}

fn list_local_branch_names(bare_repo: &Path) -> Result<Vec<String>, GitRepoError> {
    let output = run_git_output_checked(GitOperation::ForEachRef, GitNetwork::Offline, |cmd| {
        cmd.arg("--git-dir").arg(bare_repo).args([
            "for-each-ref",
            "--sort=refname",
            "--format=%(refname:lstrip=2)",
            "refs/heads",
        ])
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

fn is_branch_checked_out(bare_repo: &Path, branch: &str) -> Result<bool, GitRepoError> {
    let output = run_git_output_checked(GitOperation::WorktreeList, GitNetwork::Offline, |cmd| {
        cmd.arg("--git-dir")
            .arg(bare_repo)
            .args(["worktree", "list", "--porcelain"])
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_worktree_list_porcelain(&stdout)
        .into_iter()
        .any(|entry| {
            !entry.bare
                && !entry.prunable
                && entry.branch.as_deref() == Some(branch)
                && (entry.path.exists() || entry.locked)
        }))
}

fn parse_worktree_list_porcelain(output: &str) -> Vec<GitWorktreeEntry> {
    let mut entries = Vec::new();
    let mut current: Option<GitWorktreeEntry> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(GitWorktreeEntry {
                path: PathBuf::from(path),
                branch: None,
                bare: false,
                locked: false,
                prunable: false,
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            continue;
        };
        if let Some(branch_ref) = line.strip_prefix("branch ") {
            entry.branch = branch_ref.strip_prefix("refs/heads/").map(str::to_owned);
        } else if line == "bare" {
            entry.bare = true;
        } else if line == "locked" || line.starts_with("locked ") {
            entry.locked = true;
        } else if line == "prunable" || line.starts_with("prunable ") {
            entry.prunable = true;
        }
    }

    if let Some(entry) = current {
        entries.push(entry);
    }
    entries
}

fn has_head_commit(bare_repo: &Path) -> Result<bool, GitRepoError> {
    let output = run_git_raw(GitOperation::RevParse, GitNetwork::Offline, |cmd| {
        cmd.arg("--git-dir")
            .arg(bare_repo)
            .args(["rev-parse", "--verify", "--quiet", "HEAD"])
    })?;
    Ok(output.status.success())
}

fn read_worktree_branch(wt_git_dir: &Path) -> Option<String> {
    let symbolic = run_git_raw(GitOperation::SymbolicRef, GitNetwork::Offline, |cmd| {
        cmd.arg("--git-dir")
            .arg(wt_git_dir)
            .args(["symbolic-ref", "--short", "HEAD"])
    })
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| non_empty_trimmed_stdout(&output.stdout));
    if symbolic.is_some() {
        return symbolic;
    }
    run_git_raw(GitOperation::RevParse, GitNetwork::Offline, |cmd| {
        cmd.arg("--git-dir")
            .arg(wt_git_dir)
            .args(["rev-parse", "--short", "HEAD"])
    })
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| non_empty_trimmed_stdout(&output.stdout))
}

fn non_empty_trimmed_stdout(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn run_git_raw(
    operation: GitOperation,
    network: GitNetwork,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<Output, GitRepoError> {
    let mut cmd = Command::new("git");
    let hardened = cmd
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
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
        ]);
    let hardened = match network {
        GitNetwork::Offline => hardened.args(["-c", "core.sshCommand=/bin/false"]),
        GitNetwork::CloneRemote => hardened
            .env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes")
            .env("GIT_ALLOW_PROTOCOL", "https:ssh"),
    };
    configure(hardened)
        .output()
        .map_err(|source| GitRepoError::SpawnGit { operation, source })
}

fn run_git_output_checked(
    operation: GitOperation,
    network: GitNetwork,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<Output, GitRepoError> {
    let output = run_git_raw(operation, network, configure)?;
    if output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(GitRepoError::GitCommandFailed {
        operation,
        status: output.status.code(),
        stderr,
    })
}

fn run_git_checked(
    operation: GitOperation,
    network: GitNetwork,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<(), GitRepoError> {
    let output = run_git_output_checked(operation, network, configure)?;
    drop(output);
    Ok(())
}

fn cleanup_dir_best_effort(path: &Path) {
    if path.exists()
        && let Err(err) = fs::remove_dir_all(path)
    {
        warn!(path = %path.display(), %err, "failed to clean up partial git directory");
    }
}

fn prune_worktrees_best_effort(bare_repo: &Path) {
    if bare_repo.exists()
        && let Err(err) = run_git_checked(GitOperation::WorktreePrune, GitNetwork::Offline, |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["worktree", "prune"])
        })
    {
        warn!(repo = %bare_repo.display(), %err, "failed to prune git worktrees after cleanup");
    }
}

#[cfg(test)]
mod tests;
