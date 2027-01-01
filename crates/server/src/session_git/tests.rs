// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt::{self, Write as _};
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use beamshift_contracts::{
    GitDiffLineKindWire, GitFileChangeKindWire, GitFileGroupWire, GitHeadState, GitRepoStatus,
    GitStatusResponse, GitSyncAction, GitSyncActionWire,
};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::{SqliteStore, StoreError};
use uuid::Uuid;

use super::parse::{parse_porcelain_v2_z, parse_unified_diff};
use super::process::{
    CappedGitOutput, PRODUCTION_ALLOWED_PROTOCOLS, build_batch_ssh_command,
    is_dubious_ownership_error, map_hardened_error, redact_url_credentials,
    summarize_git_error_text,
};
use super::{
    SessionGitError, SessionGitOperation, SessionGitSyncLocks, read_file_diff, read_status,
    resolve_sync_lock_key, run_sync,
};
use crate::api::ApiError;
use crate::git_hardening::run_command_with_timeout_raw;
use crate::git_repos::{self, GitRepoError};
use crate::session_git_api::{map_session_git_error, resolve_target_repo_dir};

#[derive(Debug)]
enum TestError {
    Io(io::Error),
    Store(StoreError),
    GitRepo(GitRepoError),
    SessionGit(SessionGitError),
    Json(serde_json::Error),
    Api {
        status: StatusCode,
        code: &'static str,
    },
    Command(String),
    Assertion(&'static str),
}

impl fmt::Display for TestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::GitRepo(err) => err.fmt(formatter),
            Self::SessionGit(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Api { status, code } => write!(formatter, "{status}: {code}"),
            Self::Command(msg) => formatter.write_str(msg),
            Self::Assertion(msg) => formatter.write_str(msg),
        }
    }
}

impl Error for TestError {}

impl From<fmt::Error> for TestError {
    fn from(err: fmt::Error) -> Self {
        Self::Command(err.to_string())
    }
}

impl From<io::Error> for TestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for TestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<GitRepoError> for TestError {
    fn from(err: GitRepoError) -> Self {
        Self::GitRepo(err)
    }
}

impl From<SessionGitError> for TestError {
    fn from(err: SessionGitError) -> Self {
        Self::SessionGit(err)
    }
}

impl From<serde_json::Error> for TestError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<ApiError> for TestError {
    fn from(err: ApiError) -> Self {
        Self::Api {
            status: err.status_code(),
            code: err.error_code(),
        }
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            eprintln!("failed to clean up temp dir {}: {err}", self.path.display());
        }
    }
}

fn git_command_output(dir: &Path, args: &[&str]) -> Result<std::process::Output, TestError> {
    let output = Command::new("git")
        .current_dir(dir)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(TestError::Command(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output)
}

fn git_output(dir: &Path, args: &[&str]) -> Result<String, TestError> {
    let output = git_command_output(dir, args)?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn run_git(dir: &Path, args: &[&str]) -> Result<(), TestError> {
    let output = git_command_output(dir, args)?;
    assert!(output.status.success());
    Ok(())
}

fn run_git_expect_conflict(dir: &Path, args: &[&str]) -> Result<(), TestError> {
    let output = Command::new("git")
        .current_dir(dir)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .args(args)
        .output()?;
    if output.status.success() {
        return Err(TestError::Assertion("expected merge conflict exit status"));
    }
    Ok(())
}

fn init_repo(dir: &Path, branch: &str) -> Result<(), TestError> {
    run_git(dir, &["init", "-b", branch])
}

#[test]
fn non_git_directory_returns_non_git_status_and_rejects_sync() -> Result<(), TestError> {
    let dir = TempDir::new("beamshift-session-git-plain")?;
    fs::write(dir.path.join("notes.txt"), "hello\n")?;

    let status = read_status(&dir.path, false)?;
    assert!(!status.is_git_repo());
    assert_eq!(status.repo, GitRepoStatus::NotGitRepo);

    let encoded = serde_json::to_string(&status)?;
    let decoded: GitStatusResponse = serde_json::from_str(&encoded)?;
    assert_eq!(decoded, status);

    let fetch_err = run_sync(&dir.path, GitSyncAction::Fetch, false, None);
    assert!(matches!(fetch_err, Err(SessionGitError::NotAGitRepo)));
    Ok(())
}

#[test]
fn unborn_repo_reports_unborn_head_and_diffs_staged_files() -> Result<(), TestError> {
    let dir = TempDir::new("beamshift-session-git-unborn")?;
    init_repo(&dir.path, "main")?;
    fs::write(dir.path.join("hello.rs"), "fn main() {}\n")?;
    fs::write(dir.path.join("draft.txt"), "wip\n")?;
    run_git(&dir.path, &["add", "hello.rs"])?;

    let status = read_status(&dir.path, true)?;
    assert!(status.is_git_repo());
    assert!(status.is_primary_worktree);
    let repo = status
        .as_repo()
        .ok_or(TestError::Assertion("expected git repo snapshot"))?;
    assert_eq!(
        repo.head,
        GitHeadState::Unborn {
            branch: Some(String::from("main")),
        }
    );
    assert_eq!(repo.staged.len(), 1);
    assert_eq!(repo.staged[0].path, "hello.rs");
    assert_eq!(repo.staged[0].kind, GitFileChangeKindWire::Added);
    assert_eq!(repo.staged[0].additions, Some(1));
    assert_eq!(repo.untracked.len(), 1);
    assert_eq!(repo.untracked[0].path, "draft.txt");

    let staged_diff = read_file_diff(&dir.path, "hello.rs", None, GitFileGroupWire::Staged)?;
    assert_eq!(staged_diff.additions, 1);
    assert_eq!(staged_diff.deletions, 0);
    assert!(!staged_diff.hunks.is_empty());
    Ok(())
}

#[test]
fn detached_head_reports_oid_and_blocks_pull_and_push() -> Result<(), TestError> {
    let dir = TempDir::new("beamshift-session-git-detached")?;
    let remote_dir = TempDir::new("beamshift-session-git-detached-remote")?;
    run_git(&remote_dir.path, &["init", "--bare"])?;

    init_repo(&dir.path, "main")?;
    fs::write(dir.path.join("README.md"), "first\n")?;
    run_git(&dir.path, &["add", "README.md"])?;
    run_git(&dir.path, &["commit", "-m", "initial"])?;
    let remote_str = remote_dir.path.to_string_lossy().into_owned();
    run_git(&dir.path, &["remote", "add", "origin", &remote_str])?;
    let oid = git_output(&dir.path, &["rev-parse", "HEAD"])?;
    run_git(&dir.path, &["checkout", "--detach", &oid])?;

    let status = read_status(&dir.path, false)?;
    let repo = status
        .as_repo()
        .ok_or(TestError::Assertion("expected git repo snapshot"))?;
    assert_eq!(
        repo.head,
        GitHeadState::Detached {
            short_sha: oid[..7].to_owned(),
        }
    );
    assert!(repo.has_remote);

    assert!(matches!(
        run_sync(&dir.path, GitSyncAction::Pull, false, None),
        Err(SessionGitError::DetachedHead {
            action: GitSyncAction::Pull
        })
    ));
    assert!(matches!(
        run_sync(&dir.path, GitSyncAction::Push, false, None),
        Err(SessionGitError::DetachedHead {
            action: GitSyncAction::Push
        })
    ));
    Ok(())
}

#[test]
fn handles_staged_unstaged_untracked_spaces_binary_and_symlink_rejection() -> Result<(), TestError>
{
    let dir = TempDir::new("beamshift-session-git-changes")?;
    let outside = TempDir::new("beamshift-session-git-outside")?;
    let secret_file = outside.path.join("secret.txt");
    fs::write(&secret_file, "outside secret\n")?;

    init_repo(&dir.path, "main")?;
    fs::create_dir_all(dir.path.join("docs dir"))?;
    fs::write(dir.path.join("docs dir/guide file.md"), "line 1\nline 2\n")?;
    fs::write(dir.path.join("img.bin"), [0_u8, 159, 146, 150, 0, 1])?;
    run_git(&dir.path, &["add", "."])?;
    run_git(&dir.path, &["commit", "-m", "seed"])?;

    fs::write(
        dir.path.join("docs dir/guide file.md"),
        "line 1\nline 2 staged\nline 3\n",
    )?;
    run_git(&dir.path, &["add", "docs dir/guide file.md"])?;
    fs::write(
        dir.path.join("docs dir/guide file.md"),
        "line 1\nline 2 staged\nline 3\nline 4 unstaged\n",
    )?;
    fs::write(dir.path.join("img.bin"), [0_u8, 1, 2, 3, 4, 5])?;
    fs::write(dir.path.join("new note.txt"), "alpha\nbeta\n")?;
    fs::write(dir.path.join("raw.bin"), [0_u8, 255, 1, 2])?;
    symlink(&secret_file, dir.path.join("escape-link.txt"))?;

    let status = read_status(&dir.path, false)?;
    let repo = status
        .as_repo()
        .ok_or(TestError::Assertion("expected git repo snapshot"))?;
    assert_eq!(repo.staged.len(), 1);
    assert_eq!(repo.staged[0].path, "docs dir/guide file.md");
    assert_eq!(repo.staged[0].additions, Some(2));
    assert_eq!(repo.staged[0].deletions, Some(1));

    assert_eq!(repo.unstaged.len(), 2);
    let spaced_unstaged = repo
        .unstaged
        .iter()
        .find(|f| f.path == "docs dir/guide file.md")
        .ok_or(TestError::Assertion("missing spaced unstaged file"))?;
    assert_eq!(spaced_unstaged.additions, Some(1));
    assert_eq!(spaced_unstaged.deletions, Some(0));

    let bin_unstaged = repo
        .unstaged
        .iter()
        .find(|f| f.path == "img.bin")
        .ok_or(TestError::Assertion("missing binary unstaged file"))?;
    assert!(bin_unstaged.binary);

    let staged_diff = read_file_diff(
        &dir.path,
        "docs dir/guide file.md",
        None,
        GitFileGroupWire::Staged,
    )?;
    assert_eq!(staged_diff.additions, 2);
    assert_eq!(staged_diff.deletions, 1);

    let unstaged_diff = read_file_diff(
        &dir.path,
        "docs dir/guide file.md",
        None,
        GitFileGroupWire::Unstaged,
    )?;
    assert_eq!(unstaged_diff.additions, 1);
    assert_eq!(unstaged_diff.deletions, 0);

    let tracked_bin_diff = read_file_diff(&dir.path, "img.bin", None, GitFileGroupWire::Unstaged)?;
    assert!(tracked_bin_diff.is_binary);

    let untracked_diff =
        read_file_diff(&dir.path, "new note.txt", None, GitFileGroupWire::Untracked)?;
    assert!(!untracked_diff.is_binary);
    assert_eq!(untracked_diff.additions, 2);
    assert_eq!(untracked_diff.hunks.len(), 1);
    assert_eq!(
        untracked_diff.hunks[0].lines[0].kind,
        GitDiffLineKindWire::Addition
    );
    assert_eq!(untracked_diff.hunks[0].lines[0].content, "alpha");

    let untracked_bin = read_file_diff(&dir.path, "raw.bin", None, GitFileGroupWire::Untracked)?;
    assert!(untracked_bin.is_binary);

    let symlink_err = read_file_diff(
        &dir.path,
        "escape-link.txt",
        None,
        GitFileGroupWire::Untracked,
    );
    assert!(matches!(symlink_err, Err(SessionGitError::SymlinkRejected)));

    for bad in [
        "../secret.txt",
        "/etc/passwd",
        "",
        "a/../b",
        ".git/config",
        "sub/.git/HEAD",
        "a\\b",
    ] {
        let path_err = read_file_diff(&dir.path, bad, None, GitFileGroupWire::Untracked);
        assert!(matches!(path_err, Err(SessionGitError::InvalidPath)));
    }
    Ok(())
}

#[test]
fn handles_staged_renames_with_old_path_and_three_token_numstat() -> Result<(), TestError> {
    let dir = TempDir::new("beamshift-session-git-rename")?;
    init_repo(&dir.path, "main")?;
    fs::write(
        dir.path.join("old_name.txt"),
        "line 1\nline 2\nline 3\nline 4\nline 5\n",
    )?;
    run_git(&dir.path, &["add", "old_name.txt"])?;
    run_git(&dir.path, &["commit", "-m", "initial"])?;

    run_git(&dir.path, &["mv", "old_name.txt", "new_name.txt"])?;
    fs::write(
        dir.path.join("new_name.txt"),
        "line 1\nline 2\nline 3 edited\nline 4\nline 5\n",
    )?;
    run_git(&dir.path, &["add", "new_name.txt"])?;

    let status = read_status(&dir.path, false)?;
    let repo = status
        .as_repo()
        .ok_or(TestError::Assertion("expected git repo snapshot"))?;
    assert_eq!(repo.staged.len(), 1);
    let renamed = &repo.staged[0];
    assert_eq!(renamed.path, "new_name.txt");
    assert_eq!(renamed.old_path.as_deref(), Some("old_name.txt"));
    assert_eq!(renamed.kind, GitFileChangeKindWire::Renamed);
    assert_eq!(renamed.additions, Some(1));
    assert_eq!(renamed.deletions, Some(1));

    let rename_diff = read_file_diff(
        &dir.path,
        "new_name.txt",
        renamed.old_path.as_deref(),
        GitFileGroupWire::Staged,
    )?;
    assert_eq!(rename_diff.additions, 1);
    assert_eq!(rename_diff.deletions, 1);
    assert!(
        rename_diff
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .any(|line| line.content == "line 3 edited")
    );
    Ok(())
}

#[test]
fn handles_unmerged_entries_and_combined_conflict_diff() -> Result<(), TestError> {
    let dir = TempDir::new("beamshift-session-git-conflict")?;
    init_repo(&dir.path, "main")?;
    fs::write(dir.path.join("shared.txt"), "top\nmiddle\nbottom\n")?;
    run_git(&dir.path, &["add", "shared.txt"])?;
    run_git(&dir.path, &["commit", "-m", "base"])?;

    run_git(&dir.path, &["checkout", "-b", "feature"])?;
    fs::write(dir.path.join("shared.txt"), "top\nfrom feature\nbottom\n")?;
    run_git(&dir.path, &["commit", "-am", "feature change"])?;

    run_git(&dir.path, &["checkout", "main"])?;
    fs::write(dir.path.join("shared.txt"), "top\nfrom main\nbottom\n")?;
    run_git(&dir.path, &["commit", "-am", "main change"])?;

    run_git_expect_conflict(&dir.path, &["merge", "feature"])?;

    let status = read_status(&dir.path, false)?;
    let repo = status
        .as_repo()
        .ok_or(TestError::Assertion("expected git repo snapshot"))?;
    assert_eq!(repo.conflicts.len(), 1);
    assert_eq!(repo.conflicts[0].path, "shared.txt");
    assert_eq!(repo.conflicts[0].group, GitFileGroupWire::Conflict);
    assert_eq!(repo.conflicts[0].kind, GitFileChangeKindWire::Conflict);

    let conflict_diff = read_file_diff(&dir.path, "shared.txt", None, GitFileGroupWire::Conflict)?;
    assert!(!conflict_diff.hunks.is_empty());
    assert!(conflict_diff.hunks[0].header.starts_with("@@@ "));
    assert!(
        conflict_diff.hunks[0]
            .lines
            .iter()
            .any(|line| line.content.starts_with("<<<<<<<"))
    );
    Ok(())
}

#[test]
fn handles_literal_pathspecs_and_leading_dash_filenames() -> Result<(), TestError> {
    let dir = TempDir::new("beamshift-session-git-literal")?;
    init_repo(&dir.path, "main")?;

    let dash_name = "-notes.md";
    let glob_name = "glob*[1]?.txt";
    fs::write(dir.path.join(dash_name), "first\n")?;
    fs::write(dir.path.join(glob_name), "glob base\n")?;
    fs::write(dir.path.join("globA1X.txt"), "distractor\n")?;
    run_git(
        &dir.path,
        &["add", "--", dash_name, glob_name, "globA1X.txt"],
    )?;
    run_git(&dir.path, &["commit", "-m", "seed special filenames"])?;

    fs::write(dir.path.join(dash_name), "first\nsecond\n")?;
    fs::write(dir.path.join(glob_name), "glob base\nglob changed\n")?;
    fs::write(dir.path.join("globA1X.txt"), "distractor\nchanged too\n")?;
    fs::write(dir.path.join("-untracked.md"), "untracked dash\n")?;

    let dash_diff = read_file_diff(&dir.path, dash_name, None, GitFileGroupWire::Unstaged)?;
    assert_eq!(dash_diff.additions, 1);
    assert_eq!(dash_diff.deletions, 0);

    let glob_diff = read_file_diff(&dir.path, glob_name, None, GitFileGroupWire::Unstaged)?;
    assert_eq!(glob_diff.additions, 1);
    assert_eq!(glob_diff.deletions, 0);
    assert!(
        glob_diff
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .any(|line| line.content == "glob changed")
    );
    assert!(
        !glob_diff
            .hunks
            .iter()
            .flat_map(|hunk| &hunk.lines)
            .any(|line| line.content == "changed too")
    );

    let untracked_dash = read_file_diff(
        &dir.path,
        "-untracked.md",
        None,
        GitFileGroupWire::Untracked,
    )?;
    assert_eq!(untracked_dash.additions, 1);
    assert_eq!(untracked_dash.hunks[0].lines[0].content, "untracked dash");
    Ok(())
}

#[test]
fn sets_truncated_flag_on_large_tracked_and_untracked_diffs() -> Result<(), TestError> {
    let dir = TempDir::new("beamshift-session-git-truncation")?;
    init_repo(&dir.path, "main")?;
    fs::write(dir.path.join("tracked.txt"), "start\n")?;
    run_git(&dir.path, &["add", "tracked.txt"])?;
    run_git(&dir.path, &["commit", "-m", "seed"])?;

    let mut many_lines = String::new();
    for idx in 0..4_500 {
        writeln!(many_lines, "line-{idx}")?;
    }
    fs::write(dir.path.join("tracked.txt"), &many_lines)?;
    fs::write(dir.path.join("untracked-lines.txt"), &many_lines)?;
    fs::write(dir.path.join("untracked-bytes.txt"), "a".repeat(600 * 1024))?;

    let tracked_diff = read_file_diff(&dir.path, "tracked.txt", None, GitFileGroupWire::Unstaged)?;
    assert!(tracked_diff.truncated);

    let untracked_lines_diff = read_file_diff(
        &dir.path,
        "untracked-lines.txt",
        None,
        GitFileGroupWire::Untracked,
    )?;
    assert!(untracked_lines_diff.truncated);
    assert_eq!(untracked_lines_diff.additions, 4_000);

    let untracked_bytes_diff = read_file_diff(
        &dir.path,
        "untracked-bytes.txt",
        None,
        GitFileGroupWire::Untracked,
    )?;
    assert!(untracked_bytes_diff.truncated);
    Ok(())
}

#[test]
fn rejects_dot_git_tracked_and_ignored_files_on_untracked_group() -> Result<(), TestError> {
    let dir = TempDir::new("beamshift-session-git-untracked-guard")?;
    init_repo(&dir.path, "main")?;
    fs::write(dir.path.join(".gitignore"), "ignored.log\n")?;
    fs::write(dir.path.join("tracked.txt"), "committed\n")?;
    run_git(&dir.path, &["add", ".gitignore", "tracked.txt"])?;
    run_git(&dir.path, &["commit", "-m", "seed"])?;

    fs::write(dir.path.join("ignored.log"), "secret log\n")?;

    let dot_git_err = read_file_diff(&dir.path, ".git/config", None, GitFileGroupWire::Untracked);
    assert!(matches!(dot_git_err, Err(SessionGitError::InvalidPath)));

    let tracked_err = read_file_diff(&dir.path, "tracked.txt", None, GitFileGroupWire::Untracked);
    assert!(matches!(
        tracked_err,
        Err(SessionGitError::NotUntrackedFile)
    ));

    let ignored_err = read_file_diff(&dir.path, "ignored.log", None, GitFileGroupWire::Untracked);
    assert!(matches!(
        ignored_err,
        Err(SessionGitError::NotUntrackedFile)
    ));
    let api_err = map_session_git_error(&SessionGitError::NotUntrackedFile);
    assert_eq!(api_err.status_code(), StatusCode::NOT_FOUND);
    Ok(())
}

struct SyncedClonePair {
    bare: TempDir,
    clone_a: TempDir,
    clone_b: TempDir,
}

fn setup_synced_clone_pair() -> Result<SyncedClonePair, TestError> {
    let bare = TempDir::new("beamshift-session-git-bare")?;
    let clone_a = TempDir::new("beamshift-session-git-a")?;
    let clone_b = TempDir::new("beamshift-session-git-b")?;

    run_git(&bare.path, &["init", "--bare", "-b", "main"])?;
    let bare_url = bare.path.to_string_lossy().into_owned();

    init_repo(&clone_a.path, "main")?;
    run_git(&clone_a.path, &["remote", "add", "origin", &bare_url])?;
    fs::write(clone_a.path.join("app.txt"), "v1\n")?;
    run_git(&clone_a.path, &["add", "app.txt"])?;
    run_git(&clone_a.path, &["commit", "-m", "v1"])?;

    let no_upstream_pull = run_sync(&clone_a.path, GitSyncAction::Pull, false, None);
    assert!(matches!(
        no_upstream_pull,
        Err(SessionGitError::NoUpstream {
            action: GitSyncAction::Pull
        })
    ));

    run_git(&clone_a.path, &["push", "-u", "origin", "main"])?;
    run_git(&clone_b.path, &["clone", &bare_url, "."])?;
    Ok(SyncedClonePair {
        bare,
        clone_a,
        clone_b,
    })
}

#[test]
fn real_bare_remote_fetch_pull_push_and_non_ff_failure() -> Result<(), TestError> {
    let pair = setup_synced_clone_pair()?;
    assert!(pair.bare.path.is_dir());
    let clone_a = &pair.clone_a;
    let clone_b = &pair.clone_b;

    fs::write(clone_a.path.join("app.txt"), "v2\n")?;
    run_git(&clone_a.path, &["add", "app.txt"])?;
    run_git(&clone_a.path, &["commit", "-m", "v2"])?;

    let status_before_push = read_status(&clone_a.path, false)?;
    let repo_before_push = status_before_push
        .as_repo()
        .ok_or(TestError::Assertion("expected git repo snapshot"))?;
    assert_eq!(repo_before_push.head.ahead(), 1);
    assert_eq!(repo_before_push.head.behind(), 0);

    let push_res = run_sync(&clone_a.path, GitSyncAction::Push, false, None)?;
    assert_eq!(push_res.action, GitSyncActionWire::Push);
    assert_eq!(push_res.message, "Pushed 1 commit to origin/main");
    assert!(push_res.detail.is_some());
    assert_eq!(
        push_res
            .status
            .as_repo()
            .ok_or(TestError::Assertion("expected repo"))?
            .head
            .ahead(),
        0
    );

    let fetch_res = run_sync(&clone_b.path, GitSyncAction::Fetch, false, None)?;
    assert_eq!(fetch_res.action, GitSyncActionWire::Fetch);
    assert_eq!(fetch_res.message, "Fetched origin/main");
    let after_fetch_repo = fetch_res
        .status
        .as_repo()
        .ok_or(TestError::Assertion("expected repo"))?;
    assert_eq!(after_fetch_repo.head.behind(), 1);
    assert_eq!(after_fetch_repo.head.ahead(), 0);

    let pull_res = run_sync(&clone_b.path, GitSyncAction::Pull, false, None)?;
    assert_eq!(pull_res.action, GitSyncActionWire::Pull);
    assert_eq!(pull_res.message, "Pulled 1 commit from origin/main");
    assert_eq!(
        pull_res
            .status
            .as_repo()
            .ok_or(TestError::Assertion("expected repo"))?
            .head
            .behind(),
        0
    );
    assert_eq!(fs::read_to_string(clone_b.path.join("app.txt"))?, "v2\n");

    let noop_pull = run_sync(&clone_b.path, GitSyncAction::Pull, false, None)?;
    assert_eq!(noop_pull.message, "Already up to date");
    assert_eq!(
        noop_pull.detail.as_deref(),
        Some("Already up to date with origin/main.")
    );
    Ok(())
}

#[test]
fn real_bare_remote_rejects_non_fast_forward_pull() -> Result<(), TestError> {
    let pair = setup_synced_clone_pair()?;
    assert!(pair.bare.path.is_dir());
    let clone_a = &pair.clone_a;
    let clone_b = &pair.clone_b;

    fs::write(clone_a.path.join("a.txt"), "from a\n")?;
    run_git(&clone_a.path, &["add", "a.txt"])?;
    run_git(&clone_a.path, &["commit", "-m", "diverge a"])?;
    let diverge_push = run_sync(&clone_a.path, GitSyncAction::Push, false, None)?;
    assert_eq!(diverge_push.message, "Pushed 1 commit to origin/main");

    fs::write(clone_b.path.join("b.txt"), "from b\n")?;
    run_git(&clone_b.path, &["add", "b.txt"])?;
    run_git(&clone_b.path, &["commit", "-m", "diverge b"])?;

    let non_ff_pull = run_sync(&clone_b.path, GitSyncAction::Pull, false, None);
    assert!(matches!(
        non_ff_pull,
        Err(SessionGitError::GitCommandFailed {
            operation: SessionGitOperation::Pull,
            ..
        })
    ));
    let after_failed_pull = read_status(&clone_b.path, false)?;
    let failed_repo = after_failed_pull
        .as_repo()
        .ok_or(TestError::Assertion("expected repo"))?;
    assert!(failed_repo.conflicts.is_empty());
    assert_eq!(failed_repo.head.ahead(), 1);
    assert_eq!(failed_repo.head.behind(), 1);
    Ok(())
}

#[test]
fn target_repo_resolution_enforces_project_and_cross_project_worktree_containment()
-> Result<(), TestError> {
    let data = TempDir::new("beamshift-session-git-data")?;
    let local_dir = TempDir::new("beamshift-session-git-local")?;
    let store = SqliteStore::open(&data.path)?;

    let local_project = store.create_project(&NewProject {
        id: ProjectId::new("proj-local"),
        name: String::from("Local"),
        root_path: local_dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;

    let resolved_local = resolve_target_repo_dir(&data.path, &store, &local_project.id, None)?;
    assert_eq!(resolved_local.repo_dir, local_dir.path);
    assert!(!resolved_local.is_primary_worktree);

    let rejected_wt =
        resolve_target_repo_dir(&data.path, &store, &local_project.id, Some("wt-any"));
    let local_wt_err = rejected_wt
        .err()
        .ok_or(TestError::Assertion("expected local worktree rejection"))?;
    assert_eq!(local_wt_err.status_code(), StatusCode::BAD_REQUEST);
    assert_eq!(local_wt_err.error_code(), "worktrees_not_supported");

    let alpha_project_id = ProjectId::new("proj-a");
    let bare_alpha = git_repos::init_bare_repo(&data.path, &alpha_project_id, "main")?;
    let alpha_project = store.create_project(&NewProject {
        id: alpha_project_id.clone(),
        name: String::from("Managed A"),
        root_path: bare_alpha.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: None,
    })?;
    let alpha_wt_id = WorktreeId::new("wt-a-primary");
    let created_wt_alpha = git_repos::create_worktree(
        &data.path,
        &bare_alpha,
        &alpha_project_id,
        &alpha_wt_id,
        "main",
    )?;
    let stored_wt_alpha = store.create_worktree(&NewProjectWorktree {
        id: alpha_wt_id.clone(),
        project_id: alpha_project_id.clone(),
        name: String::from("main"),
        branch: Some(String::from("main")),
        path: created_wt_alpha.path.to_string_lossy().into_owned(),
        is_primary: true,
    })?;

    let beta_project_id = ProjectId::new("proj-b");
    let bare_beta = git_repos::init_bare_repo(&data.path, &beta_project_id, "main")?;
    let beta_project = store.create_project(&NewProject {
        id: beta_project_id.clone(),
        name: String::from("Managed B"),
        root_path: bare_beta.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: None,
    })?;
    let beta_wt_id = WorktreeId::new("wt-b-primary");
    let created_wt_beta = git_repos::create_worktree(
        &data.path,
        &bare_beta,
        &beta_project_id,
        &beta_wt_id,
        "main",
    )?;
    let stored_wt_beta = store.create_worktree(&NewProjectWorktree {
        id: beta_wt_id.clone(),
        project_id: beta_project.id.clone(),
        name: String::from("main"),
        branch: Some(String::from("main")),
        path: created_wt_beta.path.to_string_lossy().into_owned(),
        is_primary: true,
    })?;

    let resolved_default = resolve_target_repo_dir(&data.path, &store, &alpha_project.id, None)?;
    assert_eq!(resolved_default.repo_dir, created_wt_alpha.path);
    assert!(resolved_default.is_primary_worktree);

    let resolved_explicit = resolve_target_repo_dir(
        &data.path,
        &store,
        &alpha_project.id,
        Some(stored_wt_alpha.id.as_str()),
    )?;
    assert_eq!(resolved_explicit.repo_dir, created_wt_alpha.path);

    let cross_project = resolve_target_repo_dir(
        &data.path,
        &store,
        &alpha_project.id,
        Some(stored_wt_beta.id.as_str()),
    );
    let cross_err = cross_project
        .err()
        .ok_or(TestError::Assertion("expected cross-project rejection"))?;
    assert_eq!(cross_err.status_code(), StatusCode::NOT_FOUND);
    assert_eq!(cross_err.error_code(), "worktree_not_found");
    Ok(())
}

#[test]
fn redacts_embedded_url_credentials_in_git_errors() {
    assert_eq!(
        redact_url_credentials(
            "fatal: Authentication failed for 'https://alice:s3cr3t@git.example.com/org/repo.git/'"
        ),
        "fatal: Authentication failed for 'https://***@git.example.com/org/repo.git/'"
    );
    assert_eq!(
        redact_url_credentials(
            "remote: error accessing https://ghp_token123@github.com/org/repo.git"
        ),
        "remote: error accessing https://***@github.com/org/repo.git"
    );
    assert_eq!(
        redact_url_credentials("fatal: could not read from https://git.example.com/org/repo.git"),
        "fatal: could not read from https://git.example.com/org/repo.git"
    );
    assert_eq!(
        redact_url_credentials("error: https://user@corp.com:p@ss@host.example/repo.git failed"),
        "error: https://***@host.example/repo.git failed"
    );
}

#[test]
fn sync_lock_rejects_concurrent_sync_and_releases_after_guard_drop() -> Result<(), TestError> {
    let dir = TempDir::new("beamshift-session-git-lock")?;
    let locks = Arc::new(SessionGitSyncLocks::default());

    let first_guard = locks.try_acquire(&dir.path)?;
    let second_attempt = locks.try_acquire(&dir.path);
    assert!(matches!(
        second_attempt,
        Err(SessionGitError::SyncAlreadyInFlight)
    ));
    let mapped = map_session_git_error(&SessionGitError::SyncAlreadyInFlight);
    assert_eq!(mapped.status_code(), StatusCode::CONFLICT);
    assert_eq!(mapped.error_code(), "git_sync_in_flight");

    first_guard.release();
    let reacquired = locks.try_acquire(&dir.path)?;
    reacquired.release();
    Ok(())
}

#[test]
fn sibling_worktrees_share_sync_lock_key_on_common_dir() -> Result<(), TestError> {
    let data = TempDir::new("beamshift-session-git-wt-lock")?;
    let project_id = ProjectId::new("proj-wt-lock");
    let bare = git_repos::init_bare_repo(&data.path, &project_id, "main")?;

    let primary_wt_id = WorktreeId::new("wt-a");
    let primary_wt =
        git_repos::create_worktree(&data.path, &bare, &project_id, &primary_wt_id, "main")?;
    fs::write(primary_wt.path.join("seed.txt"), "seed\n")?;
    run_git(&primary_wt.path, &["add", "seed.txt"])?;
    run_git(&primary_wt.path, &["commit", "-m", "seed"])?;

    let feature_wt_id = WorktreeId::new("wt-b");
    let feature_wt =
        git_repos::create_worktree(&data.path, &bare, &project_id, &feature_wt_id, "feature")?;

    let primary_key = resolve_sync_lock_key(&primary_wt.path)?;
    let feature_key = resolve_sync_lock_key(&feature_wt.path)?;
    assert_eq!(primary_key, feature_key);
    assert_ne!(primary_wt.path, feature_wt.path);

    let locks = Arc::new(SessionGitSyncLocks::default());
    let primary_guard = locks.try_acquire(&primary_wt.path)?;
    let feature_conflict = locks.try_acquire(&feature_wt.path);
    assert!(matches!(
        feature_conflict,
        Err(SessionGitError::SyncAlreadyInFlight)
    ));
    primary_guard.release();

    let feature_guard = locks.try_acquire(&feature_wt.path)?;
    feature_guard.release();
    Ok(())
}

fn run_command_with_timeout(
    cmd: &mut Command,
    operation: SessionGitOperation,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    allow_stdout_truncation: bool,
    timeout: Duration,
) -> Result<CappedGitOutput, SessionGitError> {
    run_command_with_timeout_raw(
        cmd,
        max_stdout_bytes,
        max_stderr_bytes,
        allow_stdout_truncation,
        timeout,
    )
    .map(CappedGitOutput::from)
    .map_err(|err| map_hardened_error(operation, err))
}

#[test]
fn process_timeout_terminates_hung_process_and_returns_timeout_error() -> Result<(), TestError> {
    let mut cmd = Command::new("sh");
    let prepared = cmd.args(["-c", "sleep 30"]);
    let started = Instant::now();
    let timeout = Duration::from_millis(150);

    let result = run_command_with_timeout(
        prepared,
        SessionGitOperation::Fetch,
        64 * 1024,
        64 * 1024,
        false,
        timeout,
    );
    let elapsed = started.elapsed();

    assert!(matches!(
        result,
        Err(SessionGitError::TimedOut {
            operation: SessionGitOperation::Fetch,
            ..
        })
    ));
    assert!(elapsed < Duration::from_secs(5));

    let err = result
        .err()
        .ok_or(TestError::Assertion("expected timeout error"))?;
    let api_err = map_session_git_error(&err);
    assert_eq!(api_err.status_code(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(api_err.error_code(), "git_command_timed_out");
    Ok(())
}

#[test]
fn drains_verbose_stderr_past_cap_without_sigpipe_and_summarizes_concisely() -> Result<(), TestError>
{
    let mut cmd = Command::new("sh");
    let prepared = cmd.args([
        "-c",
        "i=0; while [ $i -lt 200 ]; do printf 'remote: noisy progress line %03d\\n' $i >&2; i=$((i+1)); done; printf 'fatal: remote hook rejected\\n' >&2; exit 0",
    ]);

    let output = run_command_with_timeout(
        prepared,
        SessionGitOperation::Push,
        64 * 1024,
        256,
        true,
        Duration::from_secs(5),
    )?;
    assert!(output.status.success());
    assert_eq!(output.stderr.len(), 256);

    let mut huge_error = String::new();
    for idx in 0..100 {
        writeln!(
            huge_error,
            "remote: verbose progress line {idx} for https://git.example.com/org/repo.git?access_token=secret{idx}"
        )?;
    }
    huge_error.push_str(
        "fatal: authentication failed for https://alice:pw@git.example.com/org/repo.git?private_token=glpat-xyz",
    );

    let summary = summarize_git_error_text(&huge_error);
    assert!(summary.contains("fatal: authentication failed"));
    assert!(summary.contains("https://***@git.example.com/org/repo.git?private_token=***"));
    assert!(!summary.contains("glpat-xyz"));
    assert!(!summary.contains("alice:pw"));
    assert!(summary.lines().count() <= 8);
    assert!(summary.chars().count() <= 603);
    Ok(())
}

#[test]
fn redacts_query_string_tokens_and_hardens_ssh_and_protocol_policy() {
    assert_eq!(
        redact_url_credentials(
            "fatal: failed for 'https://git.example.com/org/repo.git?access_token=ghp_abc123'"
        ),
        "fatal: failed for 'https://git.example.com/org/repo.git?access_token=***'"
    );
    assert_eq!(
        redact_url_credentials(
            "error: https://git.example.com/repo.git?ref=main&private_token=glpat-999&page=2"
        ),
        "error: https://git.example.com/repo.git?ref=main&private_token=***&page=2"
    );
    assert_eq!(
        redact_url_credentials(
            "https://u:p@host.example/r.git?TOKEN=t1&Api_Key=k2&KEY=k3&Secret=s4&Password=p5&AUTH=a6#frag"
        ),
        "https://***@host.example/r.git?TOKEN=***&Api_Key=***&KEY=***&Secret=***&Password=***&AUTH=***#frag"
    );

    assert_eq!(build_batch_ssh_command(None), "ssh -o BatchMode=yes");
    assert_eq!(build_batch_ssh_command(Some("  ")), "ssh -o BatchMode=yes");
    assert_eq!(
        build_batch_ssh_command(Some("ssh -i /keys/id_ed25519")),
        "ssh -o BatchMode=yes -i /keys/id_ed25519"
    );
    assert_eq!(
        build_batch_ssh_command(Some("/usr/bin/ssh -p 2222")),
        "/usr/bin/ssh -o BatchMode=yes -p 2222"
    );
    assert_eq!(
        build_batch_ssh_command(Some("ssh -o BatchMode=no -i /keys/id")),
        "ssh -o BatchMode=yes -o BatchMode=no -i /keys/id"
    );
    assert_eq!(
        build_batch_ssh_command(Some("ssh -o BatchMode=yes -i /keys/id")),
        "ssh -o BatchMode=yes -i /keys/id"
    );
    assert_eq!(
        build_batch_ssh_command(Some("env FOO=1 ssh -i /keys/id")),
        "env FOO=1 ssh -i /keys/id -o BatchMode=yes"
    );
    assert_eq!(PRODUCTION_ALLOWED_PROTOCOLS, "https:ssh");
}

#[test]
fn parses_multi_patch_type_change_and_trailing_binary_without_miscounting_headers()
-> Result<(), TestError> {
    let dir = TempDir::new("beamshift-session-git-typechange")?;
    init_repo(&dir.path, "main")?;
    fs::write(dir.path.join("target.txt"), "target content\n")?;
    fs::write(dir.path.join("entry"), "line one\nline two\n")?;
    run_git(&dir.path, &["add", "target.txt", "entry"])?;
    run_git(&dir.path, &["commit", "-m", "seed"])?;

    fs::remove_file(dir.path.join("entry"))?;
    symlink("target.txt", dir.path.join("entry"))?;

    let diff = read_file_diff(&dir.path, "entry", None, GitFileGroupWire::Unstaged)?;
    assert!(!diff.is_binary);
    assert_eq!(diff.deletions, 2);
    assert_eq!(diff.additions, 1);
    assert_eq!(diff.hunks.len(), 2);
    for hunk in &diff.hunks {
        for line in &hunk.lines {
            assert!(!line.content.starts_with("-- /dev/null"));
            assert!(!line.content.starts_with("++ b/entry"));
        }
    }

    let synthetic_multi_patch = "\
diff --git a/old.txt b/old.txt
deleted file mode 100644
index 1111111..0000000
--- a/old.txt
+++ /dev/null
@@ -1,2 +0,0 @@
-alpha
-beta
diff --git a/new.bin b/new.bin
new file mode 100644
index 0000000..2222222
Binary files /dev/null and b/new.bin differ
";
    let parsed_binary = parse_unified_diff(
        "new.bin",
        GitFileGroupWire::Staged,
        synthetic_multi_patch.as_bytes(),
        false,
    );
    assert!(parsed_binary.is_binary);
    assert_eq!(parsed_binary.deletions, 2);
    assert_eq!(parsed_binary.additions, 0);
    assert_eq!(parsed_binary.hunks.len(), 1);

    let synthetic_dash_lines = "\
diff --git a/doc.md b/doc.md
index 1111111..2222222 100644
--- a/doc.md
+++ b/doc.md
@@ -1,2 +1,2 @@
--- old divider
+++ new divider
 keep
";
    let parsed_dashes = parse_unified_diff(
        "doc.md",
        GitFileGroupWire::Unstaged,
        synthetic_dash_lines.as_bytes(),
        false,
    );
    assert!(!parsed_dashes.is_binary);
    assert_eq!(parsed_dashes.deletions, 1);
    assert_eq!(parsed_dashes.additions, 1);
    assert_eq!(parsed_dashes.hunks.len(), 1);
    assert_eq!(parsed_dashes.hunks[0].lines[0].content, "-- old divider");
    assert_eq!(parsed_dashes.hunks[0].lines[1].content, "++ new divider");
    Ok(())
}

#[test]
fn isolates_diff_suppress_blank_empty_and_uses_explicit_push_refspec() -> Result<(), TestError> {
    let pair = setup_synced_clone_pair()?;
    assert!(pair.bare.path.is_dir());
    let repo = &pair.clone_a;

    run_git(&repo.path, &["config", "diff.suppressBlankEmpty", "true"])?;
    fs::write(repo.path.join("spaced.txt"), "top\n\nmiddle\n\nbottom\n")?;
    run_git(&repo.path, &["add", "spaced.txt"])?;
    run_git(&repo.path, &["commit", "-m", "add spaced"])?;

    fs::write(
        repo.path.join("spaced.txt"),
        "top\n\nmiddle updated\n\nbottom\n",
    )?;
    let diff = read_file_diff(&repo.path, "spaced.txt", None, GitFileGroupWire::Unstaged)?;
    assert_eq!(diff.additions, 1);
    assert_eq!(diff.deletions, 1);
    assert_eq!(diff.hunks.len(), 1);
    let context_lines: Vec<_> = diff.hunks[0]
        .lines
        .iter()
        .filter(|line| line.kind == GitDiffLineKindWire::Context)
        .collect();
    assert_eq!(context_lines.len(), 4);
    assert_eq!(context_lines[1].content, "");
    assert_eq!(context_lines[1].old_line, Some(2));
    assert_eq!(context_lines[1].new_line, Some(2));
    assert_eq!(context_lines[2].content, "");
    assert_eq!(context_lines[2].old_line, Some(4));
    assert_eq!(context_lines[2].new_line, Some(4));

    run_git(&repo.path, &["checkout", "--", "spaced.txt"])?;
    run_git(&repo.path, &["config", "push.default", "matching"])?;

    run_git(&repo.path, &["checkout", "-b", "other"])?;
    fs::write(repo.path.join("other.txt"), "o1\n")?;
    run_git(&repo.path, &["add", "other.txt"])?;
    run_git(&repo.path, &["commit", "-m", "other 1"])?;
    run_git(&repo.path, &["push", "-u", "origin", "other"])?;
    fs::write(repo.path.join("other.txt"), "o2\n")?;
    run_git(&repo.path, &["commit", "-am", "other 2"])?;

    run_git(&repo.path, &["checkout", "main"])?;
    let push_res = run_sync(&repo.path, GitSyncAction::Push, false, None)?;
    assert_eq!(push_res.action, GitSyncActionWire::Push);
    assert_eq!(
        push_res
            .status
            .as_repo()
            .ok_or(TestError::Assertion("expected repo"))?
            .head
            .ahead(),
        0
    );

    let other_counts = git_output(
        &repo.path,
        &[
            "rev-list",
            "--left-right",
            "--count",
            "other...origin/other",
        ],
    )?;
    assert_eq!(other_counts, "1\t0");
    Ok(())
}

#[test]
fn handles_bare_repo_dubious_ownership_and_nested_git_repo_gracefully() -> Result<(), TestError> {
    let bare = TempDir::new("beamshift-session-git-bare-status")?;
    run_git(&bare.path, &["init", "--bare", "-b", "main"])?;

    let bare_status = read_status(&bare.path, false)?;
    assert!(!bare_status.is_git_repo());
    assert_eq!(bare_status.repo, GitRepoStatus::NotGitRepo);

    let bare_diff = read_file_diff(&bare.path, "HEAD", None, GitFileGroupWire::Unstaged);
    assert!(matches!(bare_diff, Err(SessionGitError::NotAGitRepo)));

    assert!(is_dubious_ownership_error(
        "fatal: detected dubious ownership in repository at '/srv/repo'"
    ));
    let ownership_api_err = map_session_git_error(&SessionGitError::DubiousOwnership);
    assert_eq!(ownership_api_err.status_code(), StatusCode::FORBIDDEN);
    assert_eq!(ownership_api_err.error_code(), "git_dubious_ownership");

    let outer = TempDir::new("beamshift-session-git-nested-outer")?;
    init_repo(&outer.path, "main")?;
    fs::write(outer.path.join("root.txt"), "root\n")?;
    run_git(&outer.path, &["add", "root.txt"])?;
    run_git(&outer.path, &["commit", "-m", "init"])?;

    let nested = outer.path.join("subrepo");
    fs::create_dir_all(&nested)?;
    init_repo(&nested, "main")?;
    fs::write(nested.join("inner.txt"), "inner\n")?;

    let status = read_status(&outer.path, false)?;
    let repo = status
        .as_repo()
        .ok_or(TestError::Assertion("expected outer repo snapshot"))?;
    assert!(repo.untracked.iter().any(|entry| entry.path == "subrepo/"));

    let nested_diff = read_file_diff(&outer.path, "subrepo/", None, GitFileGroupWire::Untracked)?;
    assert_eq!(nested_diff.path, "subrepo/");
    assert_eq!(nested_diff.group, GitFileGroupWire::Untracked);
    assert!(!nested_diff.is_binary);
    assert!(nested_diff.hunks.is_empty());

    for bad in ["subrepo//", ".git/", "../subrepo/", "/subrepo/"] {
        let err = read_file_diff(&outer.path, bad, None, GitFileGroupWire::Untracked);
        assert!(matches!(err, Err(SessionGitError::InvalidPath)));
    }
    Ok(())
}

#[test]
fn readonly_inspection_blocks_filter_driver_and_textconv_rce() -> Result<(), TestError> {
    let dir = TempDir::new("beamshift-session-git-filter-rce")?;
    init_repo(&dir.path, "main")?;
    fs::write(
        dir.path.join(".gitattributes"),
        "*.dat filter=evil=sub diff=evil=diff\n",
    )?;
    fs::write(dir.path.join("sample.dat"), "v1\n")?;
    run_git(&dir.path, &["add", ".gitattributes", "sample.dat"])?;
    run_git(&dir.path, &["commit", "-m", "seed"])?;

    let marker = dir.path.join("session-git-rce-marker");
    let cfg = fs::read_to_string(dir.path.join(".git").join("config"))?;
    let cfg = format!(
        "{cfg}\n[filter \"evil=sub\"]\n\tclean = sh -c 'touch {}; cat'\n\tsmudge = sh -c 'touch {}; cat'\n\tprocess = sh -c 'touch {}'\n\trequired = true\n[diff \"evil=diff\"]\n\ttextconv = sh -c 'touch {}; cat'\n",
        marker.display(),
        marker.display(),
        marker.display(),
        marker.display(),
    );
    fs::write(dir.path.join(".git").join("config"), cfg)?;

    fs::write(dir.path.join("sample.dat"), "v2\n")?;
    let status = read_status(&dir.path, false)?;
    assert!(status.is_git_repo());
    assert!(
        !marker.exists(),
        "filter/textconv executed during read_status"
    );

    let diff = read_file_diff(&dir.path, "sample.dat", None, GitFileGroupWire::Unstaged)?;
    assert_eq!(diff.path, "sample.dat");
    assert!(
        !marker.exists(),
        "filter/textconv executed during read_file_diff"
    );
    Ok(())
}

#[test]
fn push_without_upstream_sets_upstream_on_origin_for_new_and_existing_branches()
-> Result<(), TestError> {
    let bare = TempDir::new("beamshift-session-git-push-upstream-bare")?;
    let work = TempDir::new("beamshift-session-git-push-upstream-work")?;

    run_git(&bare.path, &["init", "--bare", "-b", "main"])?;
    let bare_url = bare.path.to_string_lossy().into_owned();

    init_repo(&work.path, "main")?;
    run_git(&work.path, &["remote", "add", "origin", &bare_url])?;
    fs::write(work.path.join("init.txt"), "v1\n")?;
    run_git(&work.path, &["add", "init.txt"])?;
    run_git(&work.path, &["commit", "-m", "v1"])?;

    let pull_err = run_sync(&work.path, GitSyncAction::Pull, false, None);
    assert!(matches!(
        pull_err,
        Err(SessionGitError::NoUpstream {
            action: GitSyncAction::Pull
        })
    ));

    let push_res = run_sync(&work.path, GitSyncAction::Push, false, None)?;
    assert_eq!(push_res.action, GitSyncActionWire::Push);
    assert_eq!(push_res.message, "Pushed branch to origin/main");
    assert_eq!(
        push_res.detail.as_deref(),
        Some("Remote branch updated and upstream set to origin/main.")
    );
    let after_repo = push_res
        .status
        .as_repo()
        .ok_or(TestError::Assertion("expected repo snapshot"))?;
    assert_eq!(after_repo.head.upstream(), Some("origin/main"));
    assert_eq!(after_repo.head.ahead(), 0);
    assert_eq!(after_repo.head.behind(), 0);

    run_git(&work.path, &["branch", "--unset-upstream"])?;
    let retroactive_push = run_sync(&work.path, GitSyncAction::Push, false, None)?;
    assert_eq!(retroactive_push.message, "Everything up to date");
    assert_eq!(
        retroactive_push.detail.as_deref(),
        Some("Branch is already up to date. Upstream set to origin/main.")
    );
    assert_eq!(
        retroactive_push
            .status
            .as_repo()
            .ok_or(TestError::Assertion("expected repo snapshot"))?
            .head
            .upstream(),
        Some("origin/main")
    );

    run_git(&work.path, &["checkout", "-b", "feat/new-branch"])?;
    fs::write(work.path.join("feat.txt"), "feat\n")?;
    run_git(&work.path, &["add", "feat.txt"])?;
    run_git(&work.path, &["commit", "-m", "feat"])?;

    let feat_push = run_sync(&work.path, GitSyncAction::Push, false, None)?;
    assert_eq!(feat_push.message, "Pushed branch to origin/feat/new-branch");
    assert_eq!(
        feat_push
            .status
            .as_repo()
            .ok_or(TestError::Assertion("expected repo snapshot"))?
            .head
            .upstream(),
        Some("origin/feat/new-branch")
    );
    Ok(())
}

#[test]
fn push_without_upstream_handles_single_and_ambiguous_non_origin_remotes_and_edge_heads()
-> Result<(), TestError> {
    let bare_one = TempDir::new("beamshift-session-git-single-remote-bare")?;
    let bare_two = TempDir::new("beamshift-session-git-second-remote-bare")?;
    let work = TempDir::new("beamshift-session-git-non-origin-work")?;

    run_git(&bare_one.path, &["init", "--bare", "-b", "main"])?;
    run_git(&bare_two.path, &["init", "--bare", "-b", "main"])?;
    let url_one = bare_one.path.to_string_lossy().into_owned();
    let url_two = bare_two.path.to_string_lossy().into_owned();

    init_repo(&work.path, "main")?;

    let no_remote_push = run_sync(&work.path, GitSyncAction::Push, false, None);
    assert!(matches!(no_remote_push, Err(SessionGitError::NoRemote)));

    run_git(&work.path, &["remote", "add", "upstream-remote", &url_one])?;

    let unborn_push = run_sync(&work.path, GitSyncAction::Push, false, None);
    assert!(matches!(unborn_push, Err(SessionGitError::UnbornHead)));

    fs::write(work.path.join("a.txt"), "hello\n")?;
    run_git(&work.path, &["add", "a.txt"])?;
    run_git(&work.path, &["commit", "-m", "init"])?;

    let single_push = run_sync(&work.path, GitSyncAction::Push, false, None)?;
    assert_eq!(single_push.message, "Pushed branch to upstream-remote/main");
    assert_eq!(
        single_push
            .status
            .as_repo()
            .ok_or(TestError::Assertion("expected repo snapshot"))?
            .head
            .upstream(),
        Some("upstream-remote/main")
    );

    run_git(&work.path, &["remote", "add", "mirror-remote", &url_two])?;
    run_git(&work.path, &["checkout", "-b", "feat/ambiguous"])?;

    let ambiguous_err = run_sync(&work.path, GitSyncAction::Push, false, None);
    assert!(matches!(
        ambiguous_err,
        Err(SessionGitError::AmbiguousPushRemote { ref remotes })
            if remotes == &vec![String::from("mirror-remote"), String::from("upstream-remote")]
    ));
    if let Err(err) = ambiguous_err {
        let mapped = map_session_git_error(&err);
        assert_eq!(mapped.status_code(), StatusCode::CONFLICT);
        assert_eq!(mapped.error_code(), "ambiguous_git_remote");
    }

    let pull_err = run_sync(&work.path, GitSyncAction::Pull, false, None);
    assert!(matches!(
        pull_err,
        Err(SessionGitError::NoUpstream {
            action: GitSyncAction::Pull
        })
    ));

    run_git(&work.path, &["checkout", "--detach", "HEAD"])?;
    let detached_push = run_sync(&work.path, GitSyncAction::Push, false, None);
    assert!(matches!(
        detached_push,
        Err(SessionGitError::DetachedHead {
            action: GitSyncAction::Push
        })
    ));
    Ok(())
}

#[test]
fn unknown_branch_head_sentinel_maps_to_unknown_and_blocks_push() -> Result<(), TestError> {
    let parsed_unknown = parse_porcelain_v2_z(
        b"# branch.oid 0123456789abcdef0123456789abcdef01234567\0# branch.head (unknown)\0",
    );
    let (head_unknown, _, _, _, _) = parsed_unknown.into_head_state();
    assert_eq!(head_unknown, GitHeadState::Unknown);

    let parsed_unborn_unknown =
        parse_porcelain_v2_z(b"# branch.oid (initial)\0# branch.head (unknown)\0");
    let (head_unborn, _, _, _, _) = parsed_unborn_unknown.into_head_state();
    assert_eq!(head_unborn, GitHeadState::Unborn { branch: None });

    let bare = TempDir::new("beamshift-session-git-unknown-head-bare")?;
    let work = TempDir::new("beamshift-session-git-unknown-head-work")?;
    run_git(&bare.path, &["init", "--bare", "-b", "main"])?;
    let bare_url = bare.path.to_string_lossy().into_owned();

    init_repo(&work.path, "main")?;
    run_git(&work.path, &["remote", "add", "origin", &bare_url])?;
    fs::write(work.path.join("a.txt"), "hello\n")?;
    run_git(&work.path, &["add", "a.txt"])?;
    run_git(&work.path, &["commit", "-m", "init"])?;
    run_git(&work.path, &["tag", "v1.0"])?;
    run_git(&work.path, &["symbolic-ref", "HEAD", "refs/tags/v1.0"])?;

    let status = read_status(&work.path, false)?;
    let repo = status
        .as_repo()
        .ok_or(TestError::Assertion("expected repo snapshot"))?;
    assert_eq!(repo.head, GitHeadState::Unknown);
    assert!(repo.has_remote);

    assert!(matches!(
        run_sync(&work.path, GitSyncAction::Push, false, None),
        Err(SessionGitError::NoUpstream {
            action: GitSyncAction::Push
        })
    ));
    assert!(matches!(
        run_sync(&work.path, GitSyncAction::Pull, false, None),
        Err(SessionGitError::NoUpstream {
            action: GitSyncAction::Pull
        })
    ));
    assert!(git_output(&bare.path, &["for-each-ref", "refs/heads"])?.is_empty());
    Ok(())
}

#[test]
fn push_without_porcelain_upstream_preserves_explicit_branch_tracking_config()
-> Result<(), TestError> {
    let origin = TempDir::new("beamshift-session-git-fork-origin")?;
    let fork = TempDir::new("beamshift-session-git-fork-remote")?;
    let work = TempDir::new("beamshift-session-git-fork-work")?;

    run_git(&origin.path, &["init", "--bare", "-b", "main"])?;
    run_git(&fork.path, &["init", "--bare", "-b", "main"])?;
    let origin_url = format!("file://{}", origin.path.display());
    let fork_url = format!("file://{}", fork.path.display());

    init_repo(&work.path, "main")?;
    run_git(&work.path, &["remote", "add", "origin", &origin_url])?;
    fs::write(work.path.join("base.txt"), "base\n")?;
    run_git(&work.path, &["add", "base.txt"])?;
    run_git(&work.path, &["commit", "-m", "base"])?;
    run_git(&work.path, &["push", "-u", "origin", "main"])?;

    run_git(&work.path, &["checkout", "-b", "pr-branch"])?;
    run_git(
        &work.path,
        &["config", "branch.pr-branch.remote", &fork_url],
    )?;
    run_git(
        &work.path,
        &["config", "branch.pr-branch.merge", "refs/heads/fork-pr"],
    )?;
    fs::write(work.path.join("pr.txt"), "fork pr change\n")?;
    run_git(&work.path, &["add", "pr.txt"])?;
    run_git(&work.path, &["commit", "-m", "fork pr commit"])?;
    let pr_oid = git_output(&work.path, &["rev-parse", "HEAD"])?;

    let status_before = read_status(&work.path, false)?;
    let repo_before = status_before
        .as_repo()
        .ok_or(TestError::Assertion("expected repo snapshot"))?;
    assert_eq!(
        repo_before.head,
        GitHeadState::Branch {
            name: String::from("pr-branch"),
            upstream: None,
            ahead: 0,
            behind: 0,
        }
    );

    let push_res = run_sync(&work.path, GitSyncAction::Push, false, None)?;
    assert_eq!(push_res.action, GitSyncActionWire::Push);
    assert_eq!(
        git_output(&fork.path, &["rev-parse", "refs/heads/fork-pr"])?,
        pr_oid
    );
    assert_eq!(
        git_output(
            &origin.path,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"]
        )?,
        "main"
    );
    assert_eq!(
        git_output(&work.path, &["config", "--get", "branch.pr-branch.remote"])?,
        fork_url
    );
    assert_eq!(
        git_output(&work.path, &["config", "--get", "branch.pr-branch.merge"])?,
        "refs/heads/fork-pr"
    );
    Ok(())
}

#[test]
fn push_without_porcelain_upstream_handles_partial_branch_tracking_config() -> Result<(), TestError>
{
    let origin = TempDir::new("beamshift-session-git-partial-origin")?;
    let fork = TempDir::new("beamshift-session-git-partial-fork")?;
    let work = TempDir::new("beamshift-session-git-partial-work")?;

    run_git(&origin.path, &["init", "--bare", "-b", "main"])?;
    run_git(&fork.path, &["init", "--bare", "-b", "main"])?;
    let origin_url = format!("file://{}", origin.path.display());
    let fork_url = format!("file://{}", fork.path.display());

    init_repo(&work.path, "main")?;
    run_git(&work.path, &["remote", "add", "origin", &origin_url])?;
    fs::write(work.path.join("base.txt"), "base\n")?;
    run_git(&work.path, &["add", "base.txt"])?;
    run_git(&work.path, &["commit", "-m", "base"])?;
    run_git(&work.path, &["push", "-u", "origin", "main"])?;

    run_git(&work.path, &["checkout", "-b", "remote-only", "main"])?;
    run_git(
        &work.path,
        &["config", "branch.remote-only.remote", &fork_url],
    )?;
    fs::write(work.path.join("remote-only.txt"), "remote only\n")?;
    run_git(&work.path, &["add", "remote-only.txt"])?;
    run_git(&work.path, &["commit", "-m", "remote only"])?;
    let remote_only_oid = git_output(&work.path, &["rev-parse", "HEAD"])?;

    let remote_only_push = run_sync(&work.path, GitSyncAction::Push, false, None)?;
    assert_eq!(remote_only_push.action, GitSyncActionWire::Push);
    assert_eq!(
        git_output(&fork.path, &["rev-parse", "refs/heads/remote-only"])?,
        remote_only_oid
    );
    assert_eq!(
        git_output(
            &origin.path,
            &["for-each-ref", "--format=%(refname:short)", "refs/heads"]
        )?,
        "main"
    );
    assert_eq!(
        git_output(
            &work.path,
            &["config", "--get", "branch.remote-only.remote"]
        )?,
        fork_url
    );
    assert_eq!(
        git_output(&work.path, &["config", "--get", "branch.remote-only.merge"])?,
        "refs/heads/remote-only"
    );

    run_git(&work.path, &["checkout", "-b", "merge-only", "main"])?;
    run_git(
        &work.path,
        &["config", "branch.merge-only.merge", "refs/heads/custom"],
    )?;
    let merge_only_err = run_sync(&work.path, GitSyncAction::Push, false, None);
    assert!(matches!(
        merge_only_err,
        Err(SessionGitError::NoUpstream {
            action: GitSyncAction::Push
        })
    ));
    assert_eq!(
        git_output(&work.path, &["config", "--get", "branch.merge-only.merge"])?,
        "refs/heads/custom"
    );
    Ok(())
}
