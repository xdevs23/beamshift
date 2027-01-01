// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use beamshift_confined_fs::{ConfinedPathError, ConfinedRoot, resolve_or_keep};
use beamshift_core::project::{Project, ProjectId, ProjectSourceKind};
use beamshift_core::worktree::WorktreeId;
use tracing::warn;
use uuid::Uuid;

use crate::git_hardening::{
    CapturedGitOutput, ConfigInspectTarget, GitExecLimits, GitExecWait, GitOutputBounds,
    HardenedGitExecError, HardeningProfile, MAX_REPO_STDOUT_BYTES, MAX_STDERR_BYTES,
    NETWORK_GIT_TIMEOUT, OFFLINE_GIT_TIMEOUT, run_hardened_git_command,
    run_hardened_git_command_cancellable, run_hardened_git_command_with_stdin,
};
use crate::git_prompt::GitPromptExecContext;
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
    BranchAlreadyExists {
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
    UnsafeConfigFile {
        path: PathBuf,
    },
    ConfigInspectionFailed {
        operation: GitOperation,
        status: Option<i32>,
        stderr: String,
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
    ReadGitOutput {
        operation: GitOperation,
        source: io::Error,
    },
    TimedOut {
        operation: GitOperation,
        timeout: Duration,
    },
    Cancelled {
        operation: GitOperation,
    },
    OutputTooLarge {
        operation: GitOperation,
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
            Self::BranchAlreadyExists { branch } => {
                write!(formatter, "Branch '{branch}' already exists.")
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
            Self::UnsafeConfigFile { path } => {
                write!(
                    formatter,
                    "Git configuration path {} is not a regular file.",
                    path.display()
                )
            }
            Self::ConfigInspectionFailed {
                operation,
                status,
                stderr,
            } => fmt_git_process_failure(
                formatter,
                "git config inspection before ",
                *operation,
                *status,
                stderr,
            ),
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
            Self::ReadGitOutput { operation, .. } => {
                write!(formatter, "Failed to read output from git {operation}.")
            }
            Self::TimedOut { operation, timeout } => {
                fmt_git_timeout(formatter, *operation, *timeout)
            }
            Self::Cancelled { operation } => {
                write!(formatter, "git {operation} was cancelled.")
            }
            Self::OutputTooLarge { operation } => {
                write!(formatter, "git {operation} exceeded output size limit.")
            }
            Self::GitCommandFailed {
                operation,
                status,
                stderr,
            } => fmt_git_process_failure(formatter, "git ", *operation, *status, stderr),
        }
    }
}

fn fmt_git_process_failure(
    formatter: &mut fmt::Formatter<'_>,
    prefix: &str,
    operation: GitOperation,
    status: Option<i32>,
    stderr: &str,
) -> fmt::Result {
    if !stderr.is_empty() {
        return write!(formatter, "{prefix}{operation} failed: {stderr}");
    }
    match status {
        Some(code) => write!(formatter, "{prefix}{operation} exited with status {code}."),
        None => write!(formatter, "{prefix}{operation} terminated by signal."),
    }
}

fn fmt_git_timeout(
    formatter: &mut fmt::Formatter<'_>,
    operation: GitOperation,
    timeout: Duration,
) -> fmt::Result {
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

impl Error for GitRepoError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PrepareDirectory { source, .. }
            | Self::SpawnGit { source, .. }
            | Self::ReadGitOutput { source, .. } => Some(source),
            Self::EmptyRemoteUrl
            | Self::InvalidRemoteUrl
            | Self::EmptyBranchName
            | Self::InvalidBranchName { .. }
            | Self::BaseBranchNotFound { .. }
            | Self::BranchAlreadyExists { .. }
            | Self::BranchAlreadyCheckedOut { .. }
            | Self::WorktreeDirty { .. }
            | Self::WorktreeMissing { .. }
            | Self::UntrustedWorktreePath { .. }
            | Self::UnsafeConfigFile { .. }
            | Self::ConfigInspectionFailed { .. }
            | Self::InvalidIdentifier { .. }
            | Self::NonUtf8Path { .. }
            | Self::TimedOut { .. }
            | Self::Cancelled { .. }
            | Self::OutputTooLarge { .. }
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
    let output = run_git_raw(
        GitOperation::CheckRefFormat,
        ConfigInspectTarget::None,
        GitNetwork::Offline,
        |cmd| cmd.args(["check-ref-format", "--branch", trimmed]),
    )?;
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
    run_git_checked(
        GitOperation::Init,
        ConfigInspectTarget::None,
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("init")
                .arg("--bare")
                .arg(format!("--initial-branch={branch}"))
                .arg("--")
                .arg(bare_path)
        },
    )?;

    let commit_output = run_git_output_checked(
        GitOperation::CommitTree,
        ConfigInspectTarget::GitDir(bare_path),
        GitNetwork::Offline,
        |cmd| {
            cmd.env("GIT_AUTHOR_NAME", INITIAL_COMMIT_AUTHOR_NAME)
                .env("GIT_AUTHOR_EMAIL", INITIAL_COMMIT_AUTHOR_EMAIL)
                .env("GIT_COMMITTER_NAME", INITIAL_COMMIT_AUTHOR_NAME)
                .env("GIT_COMMITTER_EMAIL", INITIAL_COMMIT_AUTHOR_EMAIL)
                .arg("--git-dir")
                .arg(bare_path)
                .args(["commit-tree", EMPTY_TREE_HASH, "-m", INITIAL_COMMIT_MESSAGE])
        },
    )?;
    let Some(commit_oid) = non_empty_trimmed_stdout(&commit_output.stdout) else {
        return Err(GitRepoError::GitCommandFailed {
            operation: GitOperation::CommitTree,
            status: commit_output.status.code(),
            stderr: String::from("commit-tree produced an empty object identifier"),
        });
    };

    let ref_name = format!("refs/heads/{branch}");
    run_git_checked(
        GitOperation::UpdateRef,
        ConfigInspectTarget::GitDir(bare_path),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_path)
                .args(["update-ref", &ref_name, &commit_oid])
        },
    )
}

pub(crate) fn clone_bare_repo(
    data_dir: &Path,
    project_id: &ProjectId,
    remote_url: &str,
    prompt_ctx: Option<&GitPromptExecContext>,
) -> Result<PathBuf, GitRepoError> {
    validate_single_segment(project_id.as_str(), "project identifier")?;
    let remote = validate_remote_url(remote_url)?;
    let repos_dir = prepare_private_subdir(data_dir, REPOS_DIR_NAME)?;
    let bare_path = repos_dir.join(format!("{}.git", project_id.as_str()));

    if let Err(err) = run_git_clone_checked(&remote, &bare_path, prompt_ctx) {
        cleanup_dir_best_effort(&bare_path);
        return Err(err);
    }

    finalize_cloned_bare_repo(&bare_path)
}

fn finalize_cloned_bare_repo(bare_path: &Path) -> Result<PathBuf, GitRepoError> {
    if let Err(err) = configure_cloned_bare_repo(bare_path) {
        cleanup_dir_best_effort(bare_path);
        return Err(err);
    }
    Ok(resolve_or_keep(bare_path.to_path_buf()))
}

struct MirroredOriginRefs {
    default_branch_mirrored: bool,
    has_head_prefix_branch: bool,
}

fn configure_cloned_bare_repo(bare_path: &Path) -> Result<(), GitRepoError> {
    run_git_checked(
        GitOperation::Config,
        ConfigInspectTarget::GitDir(bare_path),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir").arg(bare_path).args([
                "config",
                "--",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ])
        },
    )?;

    let default_branch = read_default_branch(bare_path)?;
    let mirrored = mirror_heads_to_origin_remotes(bare_path, &default_branch)?;

    if mirrored.default_branch_mirrored {
        if !mirrored.has_head_prefix_branch {
            let target_ref = format!("refs/remotes/origin/{default_branch}");
            run_git_checked(
                GitOperation::SymbolicRef,
                ConfigInspectTarget::GitDir(bare_path),
                GitNetwork::Offline,
                |cmd| {
                    cmd.arg("--git-dir").arg(bare_path).args([
                        "symbolic-ref",
                        "refs/remotes/origin/HEAD",
                        &target_ref,
                    ])
                },
            )?;
        }

        let remote_key = format!("branch.{default_branch}.remote");
        let merge_key = format!("branch.{default_branch}.merge");
        let merge_ref = format!("refs/heads/{default_branch}");
        run_git_checked(
            GitOperation::Config,
            ConfigInspectTarget::GitDir(bare_path),
            GitNetwork::Offline,
            |cmd| {
                cmd.arg("--git-dir")
                    .arg(bare_path)
                    .args(["config", "--", &remote_key, "origin"])
            },
        )?;
        run_git_checked(
            GitOperation::Config,
            ConfigInspectTarget::GitDir(bare_path),
            GitNetwork::Offline,
            |cmd| {
                cmd.arg("--git-dir")
                    .arg(bare_path)
                    .args(["config", "--", &merge_key, &merge_ref])
            },
        )?;
    }

    Ok(())
}

fn mirror_heads_to_origin_remotes(
    bare_path: &Path,
    default_branch: &str,
) -> Result<MirroredOriginRefs, GitRepoError> {
    let output = run_git_output_checked_allow_truncation(
        GitOperation::ForEachRef,
        ConfigInspectTarget::GitDir(bare_path),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir").arg(bare_path).args([
                "for-each-ref",
                "--format=%(objectname)%00%(refname:lstrip=2)",
                "refs/heads",
            ])
        },
    )?;

    let parse_slice = if output.stdout_truncated {
        match output.stdout.iter().rposition(|&byte| byte == b'\n') {
            Some(last_nl) => &output.stdout[..last_nl],
            None => &[],
        }
    } else {
        &output.stdout
    };

    let (mut mirrored, mirrored_count, mut stdin_payload) = collect_mirrored_origin_ref_updates(
        parse_slice,
        default_branch.as_bytes(),
        output.status.code(),
    )?;

    if output.stdout_truncated {
        warn!(
            repo = %bare_path.display(),
            max_bytes = MAX_REPO_STDOUT_BYTES,
            mirrored_count,
            "git for-each-ref exceeded output cap while mirroring origin refs; continuing with partial mirror"
        );
        if !mirrored.default_branch_mirrored && default_branch != "HEAD" {
            mirror_default_branch_after_truncation(
                bare_path,
                default_branch,
                &mut mirrored,
                &mut stdin_payload,
            )?;
        }
    }

    if !stdin_payload.is_empty() {
        run_git_with_stdin_checked(
            GitOperation::UpdateRef,
            ConfigInspectTarget::GitDir(bare_path),
            GitNetwork::Offline,
            stdin_payload,
            |cmd| {
                cmd.arg("--git-dir").arg(bare_path).args([
                    "update-ref",
                    "--no-deref",
                    "--stdin",
                    "-z",
                ])
            },
        )?;
    }

    Ok(mirrored)
}

fn collect_mirrored_origin_ref_updates(
    parse_slice: &[u8],
    default_branch: &[u8],
    status_code: Option<i32>,
) -> Result<(MirroredOriginRefs, usize, Vec<u8>), GitRepoError> {
    let mut default_branch_mirrored = false;
    let mut has_head_prefix_branch = false;
    let mut mirrored_count = 0_usize;
    let mut stdin_payload = Vec::new();
    for line in parse_slice.split(|&byte| byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Some(nul_pos) = line.iter().position(|&byte| byte == 0) else {
            return Err(GitRepoError::GitCommandFailed {
                operation: GitOperation::ForEachRef,
                status: status_code,
                stderr: String::from("malformed for-each-ref record while mirroring remote refs"),
            });
        };
        let oid = &line[..nul_pos];
        let branch = &line[nul_pos + 1..];
        let oid_valid = !oid.is_empty() && oid.iter().all(u8::is_ascii_hexdigit);
        let branch_valid = !branch.is_empty()
            && !branch
                .iter()
                .any(|&byte| byte == 0 || byte == b'\r' || byte == b'\n');
        if !oid_valid || !branch_valid {
            return Err(GitRepoError::GitCommandFailed {
                operation: GitOperation::ForEachRef,
                status: status_code,
                stderr: String::from("invalid ref entry returned while mirroring remote refs"),
            });
        }
        if branch == b"HEAD" {
            continue;
        }
        if branch.starts_with(b"HEAD/") {
            has_head_prefix_branch = true;
        }
        if branch == default_branch {
            default_branch_mirrored = true;
        }
        append_origin_ref_update(&mut stdin_payload, branch, oid);
        mirrored_count += 1;
    }

    Ok((
        MirroredOriginRefs {
            default_branch_mirrored,
            has_head_prefix_branch,
        },
        mirrored_count,
        stdin_payload,
    ))
}

fn mirror_default_branch_after_truncation(
    bare_path: &Path,
    default_branch: &str,
    mirrored: &mut MirroredOriginRefs,
    stdin_payload: &mut Vec<u8>,
) -> Result<(), GitRepoError> {
    let full_ref = format!("refs/heads/{default_branch}");
    let rev = run_git_raw(
        GitOperation::RevParse,
        ConfigInspectTarget::GitDir(bare_path),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir").arg(bare_path).args([
                "rev-parse",
                "--verify",
                "--quiet",
                &full_ref,
            ])
        },
    )?;
    if rev.status.success()
        && let Some(oid) = non_empty_trimmed_stdout(&rev.stdout)
        && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        if default_branch.starts_with("HEAD/") {
            mirrored.has_head_prefix_branch = true;
        }
        append_origin_ref_update(stdin_payload, default_branch.as_bytes(), oid.as_bytes());
        mirrored.default_branch_mirrored = true;
    }
    Ok(())
}

fn append_origin_ref_update(stdin_payload: &mut Vec<u8>, branch: &[u8], oid: &[u8]) {
    stdin_payload.extend_from_slice(b"update refs/remotes/origin/");
    stdin_payload.extend_from_slice(branch);
    stdin_payload.push(0);
    stdin_payload.extend_from_slice(oid);
    stdin_payload.push(0);
    stdin_payload.push(0);
}

fn run_git_clone_checked(
    remote: &str,
    bare_path: &Path,
    prompt_ctx: Option<&GitPromptExecContext>,
) -> Result<(), GitRepoError> {
    let Some(prompt_ctx) = prompt_ctx else {
        return run_git_checked(
            GitOperation::Clone,
            ConfigInspectTarget::None,
            GitNetwork::CloneRemote,
            |cmd| {
                cmd.arg("clone")
                    .arg("--bare")
                    .arg("--")
                    .arg(remote)
                    .arg(bare_path)
            },
        );
    };

    let output = run_hardened_git_command_cancellable(
        ConfigInspectTarget::None,
        HardeningProfile::Network {
            allow_protocols: "https:ssh",
            inherit_global_config: false,
        },
        &[("credential.interactive", "auto")],
        GitOutputBounds {
            max_stdout_bytes: MAX_REPO_STDOUT_BYTES,
            max_stderr_bytes: MAX_STDERR_BYTES,
            allow_stdout_truncation: false,
        },
        GitExecWait::Cancellable(prompt_ctx.cancel_token()),
        move |cmd| {
            prompt_ctx
                .apply_to_command(cmd)
                .arg("clone")
                .arg("--bare")
                .arg("--")
                .arg(remote)
                .arg(bare_path)
        },
    )
    .map_err(|err| map_hardened_exec_error(GitOperation::Clone, err))?;

    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(GitRepoError::GitCommandFailed {
        operation: GitOperation::Clone,
        status: output.status.code(),
        stderr,
    })
}

pub fn read_default_branch(bare_repo: &Path) -> Result<String, GitRepoError> {
    let symbolic = run_git_raw(
        GitOperation::SymbolicRef,
        ConfigInspectTarget::GitDir(bare_repo),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["symbolic-ref", "--short", "HEAD"])
        },
    )?;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectWorktreeBackend {
    SingleGit(PathBuf),
    RepoManifest(PathBuf),
}

impl ProjectWorktreeBackend {
    #[must_use]
    pub fn vm_git_mount_dir(&self) -> Option<PathBuf> {
        match self {
            Self::SingleGit(git_repo) => git_repo.is_dir().then(|| git_repo.clone()),
            Self::RepoManifest(repo_root) => {
                let dot_repo = repo_root.join(".repo");
                dot_repo.is_dir().then_some(dot_repo)
            }
        }
    }
}

pub fn inspect_backend_worktree(
    backend: &ProjectWorktreeBackend,
    worktree_id: &WorktreeId,
    wt_path: &Path,
) -> WorktreeGitState {
    match backend {
        ProjectWorktreeBackend::SingleGit(git_repo) => {
            inspect_worktree(git_repo, worktree_id, wt_path)
        }
        ProjectWorktreeBackend::RepoManifest(_) => {
            crate::workspace_vcs::repo_worktrees::inspect_repo_worktree(wt_path)
        }
    }
}

pub fn remove_backend_worktree(
    data_dir: &Path,
    backend: &ProjectWorktreeBackend,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    wt_path: &Path,
    force: bool,
) -> Result<(), GitRepoError> {
    match backend {
        ProjectWorktreeBackend::SingleGit(git_repo) => {
            remove_worktree(data_dir, git_repo, project_id, worktree_id, wt_path, force)
        }
        ProjectWorktreeBackend::RepoManifest(repo_root) => {
            crate::workspace_vcs::repo_worktrees::remove_repo_worktree(
                data_dir,
                repo_root,
                project_id,
                worktree_id,
                wt_path,
                force,
            )
        }
    }
}

pub fn resolve_project_git_repo(project: &Project) -> Option<PathBuf> {
    match project.source_kind {
        ProjectSourceKind::ManagedGit => Some(PathBuf::from(&project.root_path)),
        ProjectSourceKind::Local => resolve_local_git_common_dir(Path::new(&project.root_path)),
    }
}

pub fn resolve_project_worktree_backend(project: &Project) -> Option<ProjectWorktreeBackend> {
    if let Some(git_repo) = resolve_project_git_repo(project) {
        return Some(ProjectWorktreeBackend::SingleGit(git_repo));
    }
    if project.source_kind == ProjectSourceKind::Local
        && let Some(repo_root) =
            crate::workspace_vcs::repo_worktrees::resolve_local_repo_manifest_root(Path::new(
                &project.root_path,
            ))
    {
        return Some(ProjectWorktreeBackend::RepoManifest(repo_root));
    }
    None
}

pub fn resolve_local_git_common_dir(root_path: &Path) -> Option<PathBuf> {
    if root_path.as_os_str().is_empty() || !root_path.is_dir() {
        return None;
    }
    let canonical_root = fs::canonicalize(root_path).ok()?;
    if !canonical_root.is_dir() {
        return None;
    }
    let dot_git = canonical_root.join(".git");
    let dot_git_meta = fs::symlink_metadata(&dot_git).ok()?;
    if dot_git_meta.file_type().is_symlink() || !dot_git_meta.is_dir() {
        return None;
    }
    match fs::symlink_metadata(dot_git.join("commondir")) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Ok(_) | Err(_) => return None,
    }
    let head_meta = fs::symlink_metadata(dot_git.join("HEAD")).ok()?;
    if head_meta.file_type().is_symlink() || !head_meta.file_type().is_file() {
        return None;
    }
    for subdir in ["objects", "refs"] {
        let meta = fs::symlink_metadata(dot_git.join(subdir)).ok()?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return None;
        }
    }
    let canonical_dot_git = fs::canonicalize(&dot_git).ok()?;
    (canonical_dot_git.parent() == Some(canonical_root.as_path())).then_some(canonical_dot_git)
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
        if base_branch.is_some() {
            return Err(GitRepoError::BranchAlreadyExists {
                branch: valid_branch.to_owned(),
            });
        }
        if is_branch_checked_out(bare_repo, valid_branch)? {
            return Err(GitRepoError::BranchAlreadyCheckedOut {
                branch: valid_branch.to_owned(),
            });
        }
        run_git_checked(
            GitOperation::WorktreeAdd,
            ConfigInspectTarget::GitDir(bare_repo),
            GitNetwork::Offline,
            |cmd| {
                cmd.arg("--git-dir")
                    .arg(bare_repo)
                    .args(["worktree", "add", "--"])
                    .arg(wt_path)
                    .arg(valid_branch)
            },
        )
    } else if let Some(base) = base_branch {
        let base_ref = format!("refs/heads/{base}");
        run_git_checked(
            GitOperation::WorktreeAdd,
            ConfigInspectTarget::GitDir(bare_repo),
            GitNetwork::Offline,
            |cmd| {
                cmd.arg("--git-dir")
                    .arg(bare_repo)
                    .args(["worktree", "add", "-b", valid_branch, "--"])
                    .arg(wt_path)
                    .arg(&base_ref)
            },
        )
    } else if has_head_commit(bare_repo)? {
        run_git_checked(
            GitOperation::WorktreeAdd,
            ConfigInspectTarget::GitDir(bare_repo),
            GitNetwork::Offline,
            |cmd| {
                cmd.arg("--git-dir")
                    .arg(bare_repo)
                    .args(["worktree", "add", "-b", valid_branch, "--"])
                    .arg(wt_path)
                    .arg("HEAD")
            },
        )
    } else {
        run_git_checked(
            GitOperation::WorktreeAdd,
            ConfigInspectTarget::GitDir(bare_repo),
            GitNetwork::Offline,
            |cmd| {
                cmd.arg("--git-dir")
                    .arg(bare_repo)
                    .args(["worktree", "add", "--orphan", "-b", valid_branch, "--"])
                    .arg(wt_path)
            },
        )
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
            dirty: false,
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
    let dirty = match run_git_raw(
        GitOperation::Status,
        ConfigInspectTarget::GitDir(&wt_git_dir),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir")
                .arg(&wt_git_dir)
                .arg("--work-tree")
                .arg(wt_path)
                .args(["status", "--porcelain"])
        },
    ) {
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
                let status_output = run_git_output_checked(
                    GitOperation::Status,
                    ConfigInspectTarget::GitDir(&wt_git_dir),
                    GitNetwork::Offline,
                    |cmd| {
                        cmd.arg("--git-dir")
                            .arg(&wt_git_dir)
                            .arg("--work-tree")
                            .arg(&canonical_wt)
                            .args(["status", "--porcelain"])
                    },
                )?;
                if !status_output.stdout.is_empty() {
                    return Err(GitRepoError::WorktreeDirty { path: canonical_wt });
                }
            }
            run_git_checked(
                GitOperation::WorktreeRemove,
                ConfigInspectTarget::GitDir(bare_repo),
                GitNetwork::Offline,
                |cmd| {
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
                },
            )?;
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
        run_git_checked(
            GitOperation::WorktreePrune,
            ConfigInspectTarget::GitDir(bare_repo),
            GitNetwork::Offline,
            |cmd| {
                cmd.arg("--git-dir")
                    .arg(bare_repo)
                    .args(["worktree", "prune"])
            },
        )?;
    }
    Ok(())
}

pub fn delete_branch(bare_repo: &Path, branch: &str) -> Result<(), GitRepoError> {
    let valid_branch = validate_branch_name(branch)?;
    if !bare_repo.exists() || !branch_exists(bare_repo, &valid_branch)? {
        return Ok(());
    }
    run_git_checked(
        GitOperation::BranchDelete,
        ConfigInspectTarget::GitDir(bare_repo),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["branch", "-D", "--", &valid_branch])
        },
    )
}

pub(crate) fn path_overlaps_any(candidate: &Path, protected: &[PathBuf]) -> bool {
    if protected.is_empty() {
        return false;
    }
    let canon_candidate = resolve_or_keep(candidate.to_path_buf());
    protected.iter().any(|other| {
        let canon_other = resolve_or_keep(other.clone());
        canon_candidate.starts_with(&canon_other) || canon_other.starts_with(&canon_candidate)
    })
}

fn remove_confined_dir_preserving_protected(dir: &Path, protected_roots: &[PathBuf], label: &str) {
    if path_overlaps_any(dir, protected_roots) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            if path_overlaps_any(&entry_path, protected_roots) {
                continue;
            }
            let remove_result = match fs::symlink_metadata(&entry_path) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {
                    fs::remove_dir_all(&entry_path)
                }
                Ok(_) => fs::remove_file(&entry_path),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            };
            if let Err(err) = remove_result {
                warn!(
                    path = %entry_path.display(),
                    %err,
                    "failed to remove {label} entry"
                );
            }
        }
        if let Err(err) = fs::remove_dir(dir)
            && err.kind() != io::ErrorKind::DirectoryNotEmpty
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!(
                path = %dir.display(),
                %err,
                "failed to remove empty {label} directory"
            );
        }
        return;
    }
    if let Err(err) = fs::remove_dir_all(dir) {
        warn!(
            path = %dir.display(),
            %err,
            "failed to remove {label} directory"
        );
    }
}

pub fn remove_local_project_worktrees(
    data_dir: &Path,
    project_id: &ProjectId,
    git_repo: Option<&Path>,
    protected_roots: &[PathBuf],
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
        {
            remove_confined_dir_preserving_protected(
                &expected_wt_dir,
                protected_roots,
                "local project worktrees",
            );
        }
    }
    if let Some(repo) = git_repo {
        prune_worktrees_best_effort(repo);
    }
}

pub fn remove_managed_project_dirs(
    data_dir: &Path,
    project_id: &ProjectId,
    stored_root: &Path,
    protected_roots: &[PathBuf],
) {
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
        {
            remove_confined_dir_preserving_protected(
                &expected_wt_dir,
                protected_roots,
                "managed project worktrees",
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
    if path_overlaps_any(&canonical_stored_root, protected_roots) {
        warn!(
            path = %canonical_stored_root.display(),
            "kept managed bare repository because another registered project references it"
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
    let output = run_git_raw(
        GitOperation::ShowRef,
        ConfigInspectTarget::GitDir(bare_repo),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["show-ref", "--verify", "--quiet", &ref_name])
        },
    )?;
    Ok(output.status.success())
}

fn list_local_branch_names(bare_repo: &Path) -> Result<Vec<String>, GitRepoError> {
    let output = run_git_output_checked(
        GitOperation::ForEachRef,
        ConfigInspectTarget::GitDir(bare_repo),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir").arg(bare_repo).args([
                "for-each-ref",
                "--sort=refname",
                "--format=%(refname:lstrip=2)",
                "refs/heads",
            ])
        },
    )?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

fn is_branch_checked_out(bare_repo: &Path, branch: &str) -> Result<bool, GitRepoError> {
    is_branch_checked_out_elsewhere(bare_repo, branch, None)
}

pub(crate) fn is_branch_checked_out_elsewhere(
    bare_repo: &Path,
    branch: &str,
    ignore_path: Option<&Path>,
) -> Result<bool, GitRepoError> {
    let ignored_canon = ignore_path.map(|path| resolve_or_keep(path.to_path_buf()));
    let output = run_git_output_checked(
        GitOperation::WorktreeList,
        ConfigInspectTarget::GitDir(bare_repo),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["worktree", "list", "--porcelain"])
        },
    )?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_worktree_list_porcelain(&stdout)
        .into_iter()
        .any(|entry| {
            if entry.bare
                || entry.prunable
                || entry.branch.as_deref() != Some(branch)
                || !(entry.path.exists() || entry.locked)
            {
                return false;
            }
            if let Some(ignored) = ignored_canon.as_deref()
                && resolve_or_keep(entry.path.clone()) == ignored
            {
                return false;
            }
            true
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
    let output = run_git_raw(
        GitOperation::RevParse,
        ConfigInspectTarget::GitDir(bare_repo),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["rev-parse", "--verify", "--quiet", "HEAD"])
        },
    )?;
    Ok(output.status.success())
}

fn read_worktree_branch(wt_git_dir: &Path) -> Option<String> {
    let symbolic = run_git_raw(
        GitOperation::SymbolicRef,
        ConfigInspectTarget::GitDir(wt_git_dir),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir")
                .arg(wt_git_dir)
                .args(["symbolic-ref", "--short", "HEAD"])
        },
    )
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| non_empty_trimmed_stdout(&output.stdout));
    if symbolic.is_some() {
        return symbolic;
    }
    run_git_raw(
        GitOperation::RevParse,
        ConfigInspectTarget::GitDir(wt_git_dir),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir")
                .arg(wt_git_dir)
                .args(["rev-parse", "--short", "HEAD"])
        },
    )
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| non_empty_trimmed_stdout(&output.stdout))
}

fn non_empty_trimmed_stdout(stdout: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stdout).trim().to_owned();
    (!text.is_empty()).then_some(text)
}

fn map_hardened_exec_error(operation: GitOperation, err: HardenedGitExecError) -> GitRepoError {
    match err {
        HardenedGitExecError::UnsafeConfigFile { path } => GitRepoError::UnsafeConfigFile { path },
        HardenedGitExecError::ConfigInspectFailed { status, stderr } => {
            GitRepoError::ConfigInspectionFailed {
                operation,
                status,
                stderr,
            }
        }
        HardenedGitExecError::DubiousOwnership => GitRepoError::ConfigInspectionFailed {
            operation,
            status: Some(128),
            stderr: String::from("dubious ownership"),
        },
        HardenedGitExecError::OutputTooLarge => GitRepoError::OutputTooLarge { operation },
        HardenedGitExecError::TimedOut { timeout } => GitRepoError::TimedOut { operation, timeout },
        HardenedGitExecError::Cancelled => GitRepoError::Cancelled { operation },
        HardenedGitExecError::Spawn(source) => GitRepoError::SpawnGit { operation, source },
        HardenedGitExecError::ReadOutput(source) => {
            GitRepoError::ReadGitOutput { operation, source }
        }
    }
}

fn run_git_raw_with_options(
    operation: GitOperation,
    target: ConfigInspectTarget<'_>,
    network: GitNetwork,
    timeout: Duration,
    allow_stdout_truncation: bool,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CapturedGitOutput, GitRepoError> {
    let profile = match network {
        GitNetwork::Offline => HardeningProfile::Offline,
        GitNetwork::CloneRemote => HardeningProfile::Network {
            allow_protocols: "https:ssh",
            inherit_global_config: false,
        },
    };
    run_hardened_git_command(
        target,
        profile,
        &[],
        GitExecLimits {
            max_stdout_bytes: MAX_REPO_STDOUT_BYTES,
            max_stderr_bytes: MAX_STDERR_BYTES,
            allow_stdout_truncation,
            timeout,
        },
        move |cmd| {
            let prepared = match network {
                GitNetwork::Offline => cmd,
                GitNetwork::CloneRemote => cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes"),
            };
            configure(prepared)
        },
    )
    .map_err(|err| map_hardened_exec_error(operation, err))
}

fn run_git_raw_with_timeout(
    operation: GitOperation,
    target: ConfigInspectTarget<'_>,
    network: GitNetwork,
    timeout: Duration,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CapturedGitOutput, GitRepoError> {
    run_git_raw_with_options(operation, target, network, timeout, false, configure)
}

fn run_git_output_checked_allow_truncation(
    operation: GitOperation,
    target: ConfigInspectTarget<'_>,
    network: GitNetwork,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CapturedGitOutput, GitRepoError> {
    let timeout = match network {
        GitNetwork::Offline => OFFLINE_GIT_TIMEOUT,
        GitNetwork::CloneRemote => NETWORK_GIT_TIMEOUT,
    };
    let output = run_git_raw_with_options(operation, target, network, timeout, true, configure)?;
    if output.stdout_truncated || output.status.success() {
        return Ok(output);
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(GitRepoError::GitCommandFailed {
        operation,
        status: output.status.code(),
        stderr,
    })
}

fn run_git_raw(
    operation: GitOperation,
    target: ConfigInspectTarget<'_>,
    network: GitNetwork,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CapturedGitOutput, GitRepoError> {
    let timeout = match network {
        GitNetwork::Offline => OFFLINE_GIT_TIMEOUT,
        GitNetwork::CloneRemote => NETWORK_GIT_TIMEOUT,
    };
    run_git_raw_with_timeout(operation, target, network, timeout, configure)
}

fn run_git_output_checked(
    operation: GitOperation,
    target: ConfigInspectTarget<'_>,
    network: GitNetwork,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<CapturedGitOutput, GitRepoError> {
    let output = run_git_raw(operation, target, network, configure)?;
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
    target: ConfigInspectTarget<'_>,
    network: GitNetwork,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<(), GitRepoError> {
    let output = run_git_output_checked(operation, target, network, configure)?;
    drop(output);
    Ok(())
}

fn run_git_with_stdin_checked(
    operation: GitOperation,
    target: ConfigInspectTarget<'_>,
    network: GitNetwork,
    stdin_bytes: Vec<u8>,
    configure: impl FnOnce(&mut Command) -> &mut Command,
) -> Result<(), GitRepoError> {
    let (profile, timeout) = match network {
        GitNetwork::Offline => (HardeningProfile::Offline, OFFLINE_GIT_TIMEOUT),
        GitNetwork::CloneRemote => (
            HardeningProfile::Network {
                allow_protocols: "https:ssh",
                inherit_global_config: false,
            },
            NETWORK_GIT_TIMEOUT,
        ),
    };
    let output = run_hardened_git_command_with_stdin(
        target,
        profile,
        &[],
        GitExecLimits {
            max_stdout_bytes: MAX_REPO_STDOUT_BYTES,
            max_stderr_bytes: MAX_STDERR_BYTES,
            allow_stdout_truncation: false,
            timeout,
        },
        stdin_bytes,
        move |cmd| {
            let prepared = match network {
                GitNetwork::Offline => cmd,
                GitNetwork::CloneRemote => cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes"),
            };
            configure(prepared)
        },
    )
    .map_err(|err| map_hardened_exec_error(operation, err))?;

    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    Err(GitRepoError::GitCommandFailed {
        operation,
        status: output.status.code(),
        stderr,
    })
}

fn cleanup_dir_best_effort(path: &Path) {
    if path.exists()
        && let Err(err) = fs::remove_dir_all(path)
    {
        warn!(path = %path.display(), %err, "failed to clean up partial git directory");
    }
}

pub(crate) fn prune_worktrees_best_effort(bare_repo: &Path) {
    if bare_repo.exists()
        && let Err(err) = run_git_checked(
            GitOperation::WorktreePrune,
            ConfigInspectTarget::GitDir(bare_repo),
            GitNetwork::Offline,
            |cmd| {
                cmd.arg("--git-dir")
                    .arg(bare_repo)
                    .args(["worktree", "prune"])
            },
        )
    {
        warn!(repo = %bare_repo.display(), %err, "failed to prune git worktrees after cleanup");
    }
}

pub(crate) fn prepare_project_worktrees_dir(
    data_dir: &Path,
    project_id: &ProjectId,
) -> Result<PathBuf, GitRepoError> {
    validate_single_segment(project_id.as_str(), "project identifier")?;
    let worktrees_root = prepare_private_subdir(data_dir, WORKTREES_DIR_NAME)?;
    prepare_private_subdir(&worktrees_root, project_id.as_str())
}

#[must_use]
pub(crate) fn managed_project_worktrees_dir_has_entries(
    data_dir: &Path,
    project_id: &ProjectId,
) -> bool {
    if validate_single_segment(project_id.as_str(), "project identifier").is_err() {
        return false;
    }
    let worktrees_root = data_dir.join(WORKTREES_DIR_NAME);
    let Ok(wt_root) = ConfinedRoot::open(&worktrees_root) else {
        return false;
    };
    let expected = wt_root.as_path().join(project_id.as_str());
    let Ok(resolved) = wt_root.resolve_dir_nofollow(Path::new(project_id.as_str())) else {
        return false;
    };
    if resolved != expected {
        return false;
    }
    fs::read_dir(&resolved)
        .ok()
        .and_then(|mut iter| iter.next())
        .is_some()
}

#[must_use]
pub(crate) fn is_bare_git_repo(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    if fs::symlink_metadata(path.join(".git")).is_ok() {
        return false;
    }
    let head_ok = fs::symlink_metadata(path.join("HEAD"))
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file());
    let objects_ok = fs::symlink_metadata(path.join("objects"))
        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir());
    let refs_ok = fs::symlink_metadata(path.join("refs"))
        .is_ok_and(|m| !m.file_type().is_symlink() && m.is_dir());
    head_ok && objects_ok && refs_ok
}

pub(crate) fn init_git_repo_in_place(dir: &Path) -> Result<(), GitRepoError> {
    run_git_checked(
        GitOperation::Init,
        ConfigInspectTarget::None,
        GitNetwork::Offline,
        |cmd| cmd.arg("init").arg("--").arg(dir),
    )
}

#[must_use]
pub(crate) fn is_linked_worktree_of_repo(
    bare_repo: &Path,
    worktree_id: &WorktreeId,
    wt_path: &Path,
) -> bool {
    let Ok(expected_admin) = resolve_trusted_worktree_git_dir(bare_repo, worktree_id) else {
        return false;
    };
    let dot_git = wt_path.join(".git");
    let Ok(meta) = fs::symlink_metadata(&dot_git) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return false;
    }
    let Ok(raw) = fs::read_to_string(&dot_git) else {
        return false;
    };
    let Some(target_raw) = raw
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return false;
    };
    let target = if Path::new(target_raw).is_absolute() {
        PathBuf::from(target_raw)
    } else {
        wt_path.join(target_raw)
    };
    fs::canonicalize(&target).is_ok_and(|canonical| canonical == expected_admin)
}

fn read_regular_file_nofollow(path: &Path) -> Result<Option<String>, GitRepoError> {
    use std::io::Read;

    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(GitRepoError::UntrustedWorktreePath {
                    path: path.to_path_buf(),
                });
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(GitRepoError::PrepareDirectory {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    let fd = match rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(rustix::io::Errno::LOOP) => {
            return Err(GitRepoError::UntrustedWorktreePath {
                path: path.to_path_buf(),
            });
        }
        Err(err) => {
            return Err(GitRepoError::PrepareDirectory {
                path: path.to_path_buf(),
                source: io::Error::from(err),
            });
        }
    };
    let mut file = fs::File::from(fd);
    let mut buf = String::new();
    let bytes_read =
        file.read_to_string(&mut buf)
            .map_err(|source| GitRepoError::PrepareDirectory {
                path: path.to_path_buf(),
                source,
            })?;
    debug_assert_eq!(bytes_read, buf.len());
    Ok(Some(buf))
}

fn write_regular_file_nofollow(path: &Path, content: &str) -> Result<(), GitRepoError> {
    use std::io::Write;

    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_file() => {
            return Err(GitRepoError::UntrustedWorktreePath {
                path: path.to_path_buf(),
            });
        }
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(GitRepoError::PrepareDirectory {
                path: path.to_path_buf(),
                source,
            });
        }
    }
    let fd = match rustix::fs::open(
        path,
        rustix::fs::OFlags::WRONLY
            | rustix::fs::OFlags::CREATE
            | rustix::fs::OFlags::TRUNC
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::LOOP) => {
            return Err(GitRepoError::UntrustedWorktreePath {
                path: path.to_path_buf(),
            });
        }
        Err(err) => {
            return Err(GitRepoError::PrepareDirectory {
                path: path.to_path_buf(),
                source: io::Error::from(err),
            });
        }
    };
    let mut file = fs::File::from(fd);
    file.write_all(content.as_bytes())
        .map_err(|source| GitRepoError::PrepareDirectory {
            path: path.to_path_buf(),
            source,
        })
}

pub(crate) fn repair_reused_worktree_linkage(
    bare_repo: &Path,
    worktree_id: &WorktreeId,
    wt_path: &Path,
) -> Result<Option<String>, GitRepoError> {
    if !is_linked_worktree_of_repo(bare_repo, worktree_id, wt_path) {
        return Err(GitRepoError::UntrustedWorktreePath {
            path: wt_path.to_path_buf(),
        });
    }
    let wt_git_dir = resolve_trusted_worktree_git_dir(bare_repo, worktree_id)?;
    let gitdir_file = wt_git_dir.join("gitdir");
    let canonical_wt =
        fs::canonicalize(wt_path).map_err(|source| GitRepoError::PrepareDirectory {
            path: wt_path.to_path_buf(),
            source,
        })?;
    let expected_dot_git = canonical_wt.join(".git");
    if read_regular_file_nofollow(&expected_dot_git)?.is_none() {
        return Err(GitRepoError::UntrustedWorktreePath {
            path: expected_dot_git,
        });
    }
    let expected_text = format!("{}\n", path_to_utf8(&expected_dot_git)?);
    let current_matches = read_regular_file_nofollow(&gitdir_file)?
        .is_some_and(|text| text.trim() == expected_text.trim());
    if !current_matches {
        write_regular_file_nofollow(&gitdir_file, &expected_text)?;
    }
    Ok(read_worktree_branch(&wt_git_dir))
}

pub(crate) fn find_checked_out_worktree_in_project_dir(
    data_dir: &Path,
    bare_repo: &Path,
    project_id: &ProjectId,
    branch: &str,
) -> Result<Option<(WorktreeId, PathBuf)>, GitRepoError> {
    validate_single_segment(project_id.as_str(), "project identifier")?;
    let valid_branch = validate_branch_name(branch)?;
    let worktrees_root = data_dir.join(WORKTREES_DIR_NAME);
    let Ok(wt_root) = ConfinedRoot::open(&worktrees_root) else {
        return Ok(None);
    };
    let expected_project_dir = wt_root.as_path().join(project_id.as_str());
    let Ok(project_dir) = wt_root.resolve_dir_nofollow(Path::new(project_id.as_str())) else {
        return Ok(None);
    };
    if project_dir != expected_project_dir {
        return Ok(None);
    }
    let Ok(project_confined) = ConfinedRoot::open_nofollow(&project_dir) else {
        return Ok(None);
    };

    let output = run_git_output_checked(
        GitOperation::WorktreeList,
        ConfigInspectTarget::GitDir(bare_repo),
        GitNetwork::Offline,
        |cmd| {
            cmd.arg("--git-dir")
                .arg(bare_repo)
                .args(["worktree", "list", "--porcelain"])
        },
    )?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    for entry in parse_worktree_list_porcelain(&stdout) {
        if entry.bare || entry.prunable || entry.branch.as_deref() != Some(valid_branch.as_str()) {
            continue;
        }
        let Ok(resolved) = project_confined.resolve_absolute_dir_nofollow(&entry.path) else {
            continue;
        };
        if resolved.parent() != Some(project_confined.as_path()) {
            continue;
        }
        let Some(seg) = resolved.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if validate_single_segment(seg, "worktree identifier").is_ok() {
            return Ok(Some((WorktreeId::new(seg.to_owned()), resolved)));
        }
    }
    Ok(None)
}

pub(crate) fn move_aside_confined_dir(
    parent_dir: &Path,
    entry_name: &str,
) -> Result<PathBuf, GitRepoError> {
    validate_single_segment(entry_name, "directory name")?;
    let parent_root = ConfinedRoot::open_nofollow(parent_dir).map_err(|_| {
        GitRepoError::UntrustedWorktreePath {
            path: parent_dir.to_path_buf(),
        }
    })?;
    let expected_src = parent_root.as_path().join(entry_name);
    let canonical_src = parent_root
        .resolve_dir_nofollow(Path::new(entry_name))
        .map_err(|_| GitRepoError::UntrustedWorktreePath {
            path: expected_src.clone(),
        })?;
    if canonical_src != expected_src {
        return Err(GitRepoError::UntrustedWorktreePath {
            path: canonical_src,
        });
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    loop {
        let [b0, b1, b2, b3, ..] = *Uuid::new_v4().as_bytes();
        let backup_name = format!("{entry_name}.kept-{timestamp}-{b0:02x}{b1:02x}{b2:02x}{b3:02x}");
        let candidate = parent_root.as_path().join(&backup_name);
        match fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::rename(&canonical_src, &candidate).map_err(|source| {
                    GitRepoError::PrepareDirectory {
                        path: candidate.clone(),
                        source,
                    }
                })?;
                return Ok(resolve_or_keep(candidate));
            }
            Ok(_) => {}
            Err(source) => {
                return Err(GitRepoError::PrepareDirectory {
                    path: candidate,
                    source,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests;
