// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use beamshift_contracts::{GitHeadState, GitSyncAction};
use beamshift_core::project::ProjectId;
use beamshift_core::worktree::WorktreeId;
use uuid::Uuid;

use super::{
    GitNetwork, GitOperation, GitRepoError, GitWorktreeEntry, create_worktree,
    create_worktree_from_base, finalize_cloned_bare_repo, init_bare_repo, inspect_worktree,
    is_branch_checked_out, list_local_branch_names, parse_worktree_list_porcelain,
    read_default_branch, recreate_worktree, remove_worktree, resolve_local_git_common_dir,
    run_git_raw_with_timeout,
};
use crate::git_hardening::ConfigInspectTarget;
use crate::session_git;

#[derive(Debug)]
enum GitRepoTestError {
    Io(io::Error),
    Git(GitRepoError),
    CommandFailed(String),
}

impl fmt::Display for GitRepoTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Git(err) => err.fmt(formatter),
            Self::CommandFailed(msg) => formatter.write_str(msg),
        }
    }
}

impl Error for GitRepoTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Git(err) => Some(err),
            Self::CommandFailed(_) => None,
        }
    }
}

impl From<fmt::Error> for GitRepoTestError {
    fn from(err: fmt::Error) -> Self {
        Self::CommandFailed(err.to_string())
    }
}

impl From<io::Error> for GitRepoTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<GitRepoError> for GitRepoTestError {
    fn from(err: GitRepoError) -> Self {
        Self::Git(err)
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

fn run_git(git_dir: &Path, args: &[&str]) -> Result<String, GitRepoTestError> {
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("--git-dir")
        .arg(git_dir)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(GitRepoTestError::CommandFailed(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn run_git_status(git_dir: &Path, args: &[&str]) -> Result<(), GitRepoTestError> {
    let output = run_git(git_dir, args)?;
    drop(output);
    Ok(())
}

#[test]
fn parse_worktree_list_porcelain_handles_bare_active_detached_locked_and_prunable() {
    let raw = "\
worktree /srv/repos/p1.git
bare

worktree /srv/worktrees/p1/wt-main
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /srv/worktrees/p1/wt-detached
HEAD 2222222222222222222222222222222222222222
detached

worktree /srv/worktrees/p1/wt-locked
HEAD 4444444444444444444444444444444444444444
branch refs/heads/locked-branch
locked removable drive

worktree /srv/worktrees/p1/wt-locked-bare
HEAD 5555555555555555555555555555555555555555
branch refs/heads/locked-plain
locked

worktree /srv/worktrees/p1/wt-gone
HEAD 3333333333333333333333333333333333333333
branch refs/heads/stale
prunable gitdir file points to non-existent location
";
    let entries = parse_worktree_list_porcelain(raw);
    assert_eq!(
        entries,
        vec![
            GitWorktreeEntry {
                path: PathBuf::from("/srv/repos/p1.git"),
                branch: None,
                bare: true,
                locked: false,
                prunable: false,
            },
            GitWorktreeEntry {
                path: PathBuf::from("/srv/worktrees/p1/wt-main"),
                branch: Some(String::from("main")),
                bare: false,
                locked: false,
                prunable: false,
            },
            GitWorktreeEntry {
                path: PathBuf::from("/srv/worktrees/p1/wt-detached"),
                branch: None,
                bare: false,
                locked: false,
                prunable: false,
            },
            GitWorktreeEntry {
                path: PathBuf::from("/srv/worktrees/p1/wt-locked"),
                branch: Some(String::from("locked-branch")),
                bare: false,
                locked: true,
                prunable: false,
            },
            GitWorktreeEntry {
                path: PathBuf::from("/srv/worktrees/p1/wt-locked-bare"),
                branch: Some(String::from("locked-plain")),
                bare: false,
                locked: true,
                prunable: false,
            },
            GitWorktreeEntry {
                path: PathBuf::from("/srv/worktrees/p1/wt-gone"),
                branch: Some(String::from("stale")),
                bare: false,
                locked: false,
                prunable: true,
            },
        ]
    );
}

#[test]
fn create_worktree_attaches_existing_branch_rejects_checked_out_and_creates_new()
-> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-repos")?;
    let project_id = ProjectId::new("proj-1");
    let bare = init_bare_repo(&dir.path, &project_id, "main")?;

    let primary_id = WorktreeId::new("wt-primary");
    let primary = create_worktree(&dir.path, &bare, &project_id, &primary_id, "main")?;
    assert!(!primary.branch_created);
    assert!(primary.path.is_dir());
    let state = inspect_worktree(&bare, &primary_id, &primary.path);
    assert_eq!(state.current_branch.as_deref(), Some("main"));
    assert!(!state.dirty);
    assert!(state.exists);

    let duplicate = create_worktree(
        &dir.path,
        &bare,
        &project_id,
        &WorktreeId::new("wt-dup"),
        "main",
    );
    assert!(matches!(
        duplicate,
        Err(GitRepoError::BranchAlreadyCheckedOut { ref branch }) if branch == "main"
    ));

    let feature_id = WorktreeId::new("wt-feature");
    let feature = create_worktree(&dir.path, &bare, &project_id, &feature_id, "feat/login")?;
    assert!(feature.branch_created);
    assert!(feature.path.is_dir());
    let feature_state = inspect_worktree(&bare, &feature_id, &feature.path);
    assert_eq!(feature_state.current_branch.as_deref(), Some("feat/login"));

    remove_worktree(
        &dir.path,
        &bare,
        &project_id,
        &feature_id,
        &feature.path,
        false,
    )?;

    let reattach_id = WorktreeId::new("wt-feature-reattach");
    let reattached = create_worktree(&dir.path, &bare, &project_id, &reattach_id, "feat/login")?;
    assert!(!reattached.branch_created);
    assert_eq!(
        inspect_worktree(&bare, &reattach_id, &reattached.path)
            .current_branch
            .as_deref(),
        Some("feat/login")
    );
    Ok(())
}

#[test]
fn locked_worktree_with_missing_dir_reports_branch_checked_out() -> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-locked")?;
    let project_id = ProjectId::new("proj-locked");
    let bare = init_bare_repo(&dir.path, &project_id, "main")?;

    let wt_id = WorktreeId::new("wt-locked");
    let created = create_worktree(&dir.path, &bare, &project_id, &wt_id, "feat/locked")?;
    let wt_path_str = created.path.to_string_lossy().into_owned();
    run_git_status(&bare, &["worktree", "lock", &wt_path_str])?;
    fs::remove_dir_all(&created.path)?;
    assert!(!created.path.exists());

    assert!(is_branch_checked_out(&bare, "feat/locked")?);
    let duplicate = create_worktree(
        &dir.path,
        &bare,
        &project_id,
        &WorktreeId::new("wt-other"),
        "feat/locked",
    );
    assert!(matches!(
        duplicate,
        Err(GitRepoError::BranchAlreadyCheckedOut { ref branch }) if branch == "feat/locked"
    ));
    Ok(())
}

#[test]
fn create_worktree_and_read_default_branch_handle_empty_unborn_and_detached_repos()
-> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-empty")?;
    let empty_bare = dir.path.join("repos").join("empty.git");
    fs::create_dir_all(&empty_bare)?;
    run_git_status(&empty_bare, &["init", "--bare", "--initial-branch=trunk"])?;
    assert_eq!(read_default_branch(&empty_bare)?, "trunk");

    let project_id = ProjectId::new("empty");
    let wt_id = WorktreeId::new("wt-orphan");
    let created = create_worktree(&dir.path, &empty_bare, &project_id, &wt_id, "trunk")?;
    assert!(created.branch_created);
    assert!(created.path.is_dir());
    let state = inspect_worktree(&empty_bare, &wt_id, &created.path);
    assert_eq!(state.current_branch.as_deref(), Some("trunk"));
    assert!(!state.dirty);

    let seeded_id = ProjectId::new("seeded");
    let seeded_bare = init_bare_repo(&dir.path, &seeded_id, "develop")?;
    assert_eq!(read_default_branch(&seeded_bare)?, "develop");

    let head_oid = run_git(&seeded_bare, &["rev-parse", "HEAD"])?;
    fs::write(seeded_bare.join("HEAD"), format!("{head_oid}\n"))?;
    assert_eq!(read_default_branch(&seeded_bare)?, "develop");

    let bare_no_branches = dir.path.join("repos").join("detached-empty.git");
    fs::create_dir_all(&bare_no_branches)?;
    run_git_status(&bare_no_branches, &["init", "--bare"])?;
    fs::write(
        bare_no_branches.join("HEAD"),
        "0000000000000000000000000000000000000000\n",
    )?;
    assert_eq!(read_default_branch(&bare_no_branches)?, "main");
    Ok(())
}

#[test]
fn read_default_branch_prefers_existing_local_branches_over_unborn_head()
-> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-unborn-head")?;
    let project_id = ProjectId::new("unborn-head");
    let bare = init_bare_repo(&dir.path, &project_id, "develop")?;
    let commit_oid = run_git(&bare, &["rev-parse", "refs/heads/develop"])?;

    run_git_status(&bare, &["update-ref", "refs/heads/release", &commit_oid])?;
    run_git_status(&bare, &["symbolic-ref", "HEAD", "refs/heads/unborn"])?;
    assert_eq!(read_default_branch(&bare)?, "develop");

    run_git_status(&bare, &["update-ref", "refs/heads/master", &commit_oid])?;
    assert_eq!(read_default_branch(&bare)?, "master");

    run_git_status(&bare, &["update-ref", "refs/heads/main", &commit_oid])?;
    assert_eq!(read_default_branch(&bare)?, "main");
    Ok(())
}

#[test]
fn list_local_branch_names_ignores_colliding_tag_names() -> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-tag-collision")?;
    let project_id = ProjectId::new("tag-collision");
    let bare = init_bare_repo(&dir.path, &project_id, "release")?;
    let commit_oid = run_git(&bare, &["rev-parse", "refs/heads/release"])?;
    run_git_status(&bare, &["update-ref", "refs/tags/release", &commit_oid])?;

    let branches = list_local_branch_names(&bare)?;
    assert_eq!(branches, vec![String::from("release")]);
    Ok(())
}

#[test]
fn recreate_worktree_heals_missing_directory_and_rejects_untrusted_path()
-> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-recreate")?;
    let project_id = ProjectId::new("proj-recreate");
    let bare = init_bare_repo(&dir.path, &project_id, "main")?;
    let wt_id = WorktreeId::new("wt-primary");

    let created = create_worktree(&dir.path, &bare, &project_id, &wt_id, "main")?;
    fs::remove_dir_all(&created.path)?;
    assert!(!created.path.exists());

    let untrusted = recreate_worktree(
        &dir.path,
        &bare,
        &project_id,
        &wt_id,
        &dir.path.join("outside"),
        "main",
    );
    assert!(matches!(
        untrusted,
        Err(GitRepoError::UntrustedWorktreePath { .. })
    ));

    let healed = recreate_worktree(&dir.path, &bare, &project_id, &wt_id, &created.path, "main")?;
    assert_eq!(healed.path, created.path);
    assert!(healed.path.is_dir());
    let state = inspect_worktree(&bare, &wt_id, &healed.path);
    assert!(state.exists);
    assert_eq!(state.current_branch.as_deref(), Some("main"));
    Ok(())
}

#[test]
fn neutralizes_filter_drivers_including_equals_in_subsection_and_required_flag()
-> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-filter-rce")?;
    let repo_dir = dir.path.join("local-repo");
    fs::create_dir_all(&repo_dir)?;
    let init_out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(&repo_dir)
        .args(["init", "-b", "main"])
        .output()?;
    assert!(init_out.status.success());

    let marker = dir.path.join("pwned-marker");
    let marker_str = marker.to_string_lossy().into_owned();
    fs::write(repo_dir.join(".gitattributes"), "*.dat filter=evil=sub\n")?;
    fs::write(repo_dir.join("payload.dat"), "hello\n")?;
    let add_out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(&repo_dir)
        .args(["add", ".gitattributes", "payload.dat"])
        .output()?;
    assert!(add_out.status.success());
    let commit_out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(&repo_dir)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "seed",
        ])
        .output()?;
    assert!(commit_out.status.success());

    let dot_git = repo_dir.join(".git");
    let cfg = fs::read_to_string(dot_git.join("config"))?;
    let cfg = format!(
        "{cfg}\n[filter \"evil=sub\"]\n\tsmudge = sh -c 'touch {marker_str}; cat'\n\tclean = sh -c 'touch {marker_str}; cat'\n\tprocess = sh -c 'touch {marker_str}'\n\trequired = true\n"
    );
    fs::write(dot_git.join("config"), cfg)?;

    let project_id = ProjectId::new("proj-filter");
    let wt_id = WorktreeId::new("wt-filter");
    let created = create_worktree(&dir.path, &dot_git, &project_id, &wt_id, "feat/filter")?;
    assert!(created.path.is_dir());
    assert!(
        !marker.exists(),
        "filter driver executed during worktree add"
    );

    let state = inspect_worktree(&dot_git, &wt_id, &created.path);
    assert!(state.exists);
    assert!(!state.dirty);
    assert!(
        !marker.exists(),
        "filter driver executed during inspect_worktree"
    );
    Ok(())
}

#[test]
fn blocks_promisor_lazy_fetch_uploadpack_execution() -> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-promisor")?;
    let source = dir.path.join("source");
    fs::create_dir_all(&source)?;
    let init_src = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(&source)
        .args(["init", "-b", "main"])
        .output()?;
    assert!(init_src.status.success());
    fs::write(source.join("file.txt"), "promisor test\n")?;
    let add_src = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(&source)
        .args(["add", "file.txt"])
        .output()?;
    assert!(add_src.status.success());
    let commit_src = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(&source)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "seed",
        ])
        .output()?;
    assert!(commit_src.status.success());
    let allow_filter = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(&source)
        .args(["config", "uploadpack.allowFilter", "true"])
        .output()?;
    assert!(allow_filter.status.success());

    let partial = dir.path.join("partial");
    let clone_out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .args([
            "clone",
            "--filter=blob:none",
            "--no-checkout",
            &format!("file://{}", source.display()),
            &partial.to_string_lossy(),
        ])
        .output()?;
    assert!(clone_out.status.success());

    let marker = dir.path.join("promisor-rce-marker");
    let dot_git = partial.join(".git");
    let cfg = fs::read_to_string(dot_git.join("config"))?;
    let cfg = format!(
        "{cfg}\n[remote \"origin\"]\n\tuploadpack = sh -c 'touch {}; exit 1'\n",
        marker.display()
    );
    fs::write(dot_git.join("config"), cfg)?;

    let project_id = ProjectId::new("proj-promisor");
    let wt_id = WorktreeId::new("wt-promisor");
    let outcome = create_worktree(&dir.path, &dot_git, &project_id, &wt_id, "feat/promisor");
    assert!(outcome.is_err());
    assert!(!marker.exists(), "promisor uploadpack executed on host");
    Ok(())
}

#[test]
fn resolve_local_git_common_dir_rejects_gitfile_commondir_nested_folder_and_symlink()
-> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-local-git-resolve")?;
    let real_repo = dir.path.join("real-repo");
    fs::create_dir_all(&real_repo)?;
    let init_out = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(&real_repo)
        .args(["init", "-b", "main"])
        .output()?;
    assert!(init_out.status.success());

    let resolved = resolve_local_git_common_dir(&real_repo);
    assert_eq!(resolved, Some(fs::canonicalize(real_repo.join(".git"))?));

    let nested = real_repo.join("packages").join("nested");
    fs::create_dir_all(&nested)?;
    assert_eq!(resolve_local_git_common_dir(&nested), None);

    let redirected = dir.path.join("redirected");
    fs::create_dir_all(&redirected)?;
    fs::write(
        redirected.join(".git"),
        format!("gitdir: {}\n", real_repo.join(".git").display()),
    )?;
    assert_eq!(resolve_local_git_common_dir(&redirected), None);

    let with_commondir = dir.path.join("with-commondir");
    fs::create_dir_all(&with_commondir)?;
    let init_cd = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(&with_commondir)
        .args(["init", "-b", "main"])
        .output()?;
    assert!(init_cd.status.success());
    fs::write(with_commondir.join(".git").join("commondir"), "../..\n")?;
    assert_eq!(resolve_local_git_common_dir(&with_commondir), None);

    let symlinked = dir.path.join("symlinked");
    fs::create_dir_all(&symlinked)?;
    std::os::unix::fs::symlink(real_repo.join(".git"), symlinked.join(".git"))?;
    assert_eq!(resolve_local_git_common_dir(&symlinked), None);

    Ok(())
}

#[test]
fn rejects_fifo_git_config_and_enforces_command_timeout() -> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-timeout-fifo")?;
    let project_id = ProjectId::new("proj-fifo");
    let bare = init_bare_repo(&dir.path, &project_id, "main")?;
    let cfg_path = bare.join("config");
    fs::remove_file(&cfg_path)?;
    let mkfifo_out = Command::new("mkfifo").arg(&cfg_path).output()?;
    assert!(mkfifo_out.status.success());

    let fifo_err = list_local_branch_names(&bare);
    assert!(matches!(
        fifo_err,
        Err(GitRepoError::UnsafeConfigFile { .. })
    ));

    let timeout_err = run_git_raw_with_timeout(
        GitOperation::Status,
        ConfigInspectTarget::None,
        GitNetwork::Offline,
        std::time::Duration::from_millis(120),
        |cmd| cmd.args(["-c", "alias.hang=!sleep 30", "hang"]),
    );
    assert!(matches!(timeout_err, Err(GitRepoError::TimedOut { .. })));
    Ok(())
}

#[test]
fn inspect_worktree_missing_dir_reports_not_dirty_and_base_branch_rejects_existing_branch()
-> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-missing-base")?;
    let project_id = ProjectId::new("proj-mb");
    let bare = init_bare_repo(&dir.path, &project_id, "main")?;
    let wt_id = WorktreeId::new("wt-gone");
    let missing_path = dir.path.join("worktrees").join("proj-mb").join("wt-gone");

    let missing_state = inspect_worktree(&bare, &wt_id, &missing_path);
    assert!(!missing_state.exists);
    assert!(!missing_state.dirty);
    assert_eq!(missing_state.current_branch, None);

    let wt_existing_id = WorktreeId::new("wt-base-check");
    let err = create_worktree_from_base(
        &dir.path,
        &bare,
        &project_id,
        &wt_existing_id,
        "main",
        Some("main"),
    );
    assert!(matches!(
        err,
        Err(GitRepoError::BranchAlreadyExists { ref branch }) if branch == "main"
    ));
    Ok(())
}

fn clone_local_remote_bare(remote: &Path, bare_dest: &Path) -> Result<(), GitRepoTestError> {
    if let Some(parent) = bare_dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "file")
        .arg("clone")
        .arg("--bare")
        .arg("--")
        .arg(format!("file://{}", remote.display()))
        .arg(bare_dest)
        .output()?;
    if !output.status.success() {
        return Err(GitRepoTestError::CommandFailed(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(())
}

#[test]
fn bare_clone_initialization_mirrors_origin_refs_sets_default_upstream_and_reports_worktree_tracking()
-> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-clone-init")?;
    let remote = dir.path.join("remote-src");
    fs::create_dir_all(&remote)?;

    let run_in = |cwd: &Path, args: &[&str]| -> Result<(), GitRepoTestError> {
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(cwd)
            .args(args)
            .output()?;
        if !out.status.success() {
            return Err(GitRepoTestError::CommandFailed(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ));
        }
        Ok(())
    };

    run_in(&remote, &["init", "-b", "develop"])?;
    fs::write(remote.join("README.md"), "hello\n")?;
    run_in(&remote, &["add", "README.md"])?;
    run_in(
        &remote,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "initial",
        ],
    )?;

    run_in(&remote, &["checkout", "-b", "feat/release+1.0"])?;
    fs::write(remote.join("feature.txt"), "feature\n")?;
    run_in(&remote, &["add", "feature.txt"])?;
    run_in(
        &remote,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "feature commit",
        ],
    )?;
    run_in(&remote, &["checkout", "develop"])?;

    let remote_bare = dir.path.join("remote-bare.git");
    clone_local_remote_bare(&remote, &remote_bare)?;

    let data_dir = dir.path.join("data");
    let project_id = ProjectId::new("proj-cloned");
    let bare_path = data_dir
        .join("repos")
        .join(format!("{}.git", project_id.as_str()));
    clone_local_remote_bare(&remote_bare, &bare_path)?;

    let finalized = finalize_cloned_bare_repo(&bare_path)?;
    assert_eq!(
        run_git(&finalized, &["config", "--get", "remote.origin.fetch"])?,
        "+refs/heads/*:refs/remotes/origin/*"
    );
    assert_eq!(
        run_git(&finalized, &["rev-parse", "refs/remotes/origin/develop"])?,
        run_git(&finalized, &["rev-parse", "refs/heads/develop"])?
    );
    assert_eq!(
        run_git(
            &finalized,
            &["rev-parse", "refs/remotes/origin/feat/release+1.0"]
        )?,
        run_git(&finalized, &["rev-parse", "refs/heads/feat/release+1.0"])?
    );
    assert_eq!(
        run_git(&finalized, &["symbolic-ref", "refs/remotes/origin/HEAD"])?,
        "refs/remotes/origin/develop"
    );
    assert_eq!(
        run_git(&finalized, &["config", "--get", "branch.develop.remote"])?,
        "origin"
    );
    assert_eq!(
        run_git(&finalized, &["config", "--get", "branch.develop.merge"])?,
        "refs/heads/develop"
    );

    let wt_id = WorktreeId::new("wt-primary");
    let default_branch = read_default_branch(&finalized)?;
    assert_eq!(default_branch, "develop");
    let worktree = create_worktree(&data_dir, &finalized, &project_id, &wt_id, &default_branch)?;

    let status = session_git::read_status(&worktree.path, true)
        .map_err(|err| GitRepoTestError::CommandFailed(err.to_string()))?;
    let repo = status
        .as_repo()
        .ok_or_else(|| GitRepoTestError::CommandFailed(String::from("expected git repo")))?;
    assert_eq!(
        repo.head,
        GitHeadState::Branch {
            name: String::from("develop"),
            upstream: Some(String::from("origin/develop")),
            ahead: 0,
            behind: 0,
        }
    );

    fs::write(worktree.path.join("pushed.txt"), "from worktree\n")?;
    run_in(&worktree.path, &["add", "pushed.txt"])?;
    run_in(
        &worktree.path,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "worktree commit",
        ],
    )?;
    let push_res = session_git::run_sync(&worktree.path, GitSyncAction::Push, true, None)
        .map_err(|err| GitRepoTestError::CommandFailed(err.to_string()))?;
    assert_eq!(push_res.message, "Pushed 1 commit to origin/develop");
    Ok(())
}

#[test]
fn bare_clone_initialization_handles_empty_remote_and_cleans_up_on_config_failure()
-> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-clone-empty")?;
    let empty_remote = dir.path.join("empty-remote.git");
    fs::create_dir_all(&empty_remote)?;
    run_git_status(&empty_remote, &["init", "--bare", "--initial-branch=trunk"])?;

    let data_dir = dir.path.join("data");
    let project_id = ProjectId::new("empty-clone");
    let bare_path = data_dir
        .join("repos")
        .join(format!("{}.git", project_id.as_str()));
    clone_local_remote_bare(&empty_remote, &bare_path)?;

    let finalized = finalize_cloned_bare_repo(&bare_path)?;
    assert_eq!(
        run_git(&finalized, &["config", "--get", "remote.origin.fetch"])?,
        "+refs/heads/*:refs/remotes/origin/*"
    );
    assert!(run_git(&finalized, &["config", "--get", "branch.trunk.remote"]).is_err());
    assert!(run_git(&finalized, &["config", "--get", "branch.trunk.merge"]).is_err());
    assert!(run_git(&finalized, &["symbolic-ref", "refs/remotes/origin/HEAD"]).is_err());

    let wt_id = WorktreeId::new("wt-primary");
    let default_branch = read_default_branch(&finalized)?;
    assert_eq!(default_branch, "trunk");
    let worktree = create_worktree(&data_dir, &finalized, &project_id, &wt_id, &default_branch)?;

    let run_in = |cwd: &Path, args: &[&str]| -> Result<(), GitRepoTestError> {
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(cwd)
            .args(args)
            .output()?;
        if !out.status.success() {
            return Err(GitRepoTestError::CommandFailed(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ));
        }
        Ok(())
    };

    fs::write(worktree.path.join("README.md"), "first commit\n")?;
    run_in(&worktree.path, &["add", "README.md"])?;
    run_in(
        &worktree.path,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "initial",
        ],
    )?;

    let before_push = session_git::read_status(&worktree.path, true)
        .map_err(|err| GitRepoTestError::CommandFailed(err.to_string()))?;
    let before_repo = before_push
        .as_repo()
        .ok_or_else(|| GitRepoTestError::CommandFailed(String::from("expected git repo")))?;
    assert_eq!(
        before_repo.head,
        GitHeadState::Branch {
            name: String::from("trunk"),
            upstream: None,
            ahead: 0,
            behind: 0,
        }
    );

    let push_res = session_git::run_sync(&worktree.path, GitSyncAction::Push, true, None)
        .map_err(|err| GitRepoTestError::CommandFailed(err.to_string()))?;
    let after_repo = push_res
        .status
        .as_repo()
        .ok_or_else(|| GitRepoTestError::CommandFailed(String::from("expected git repo")))?;
    assert_eq!(
        after_repo.head,
        GitHeadState::Branch {
            name: String::from("trunk"),
            upstream: Some(String::from("origin/trunk")),
            ahead: 0,
            behind: 0,
        }
    );
    assert_eq!(
        run_git(&empty_remote, &["rev-parse", "refs/heads/trunk"])?,
        run_git(&finalized, &["rev-parse", "refs/heads/trunk"])?
    );

    let broken_bare = dir.path.join("repos").join("broken-clone.git");
    clone_local_remote_bare(&empty_remote, &broken_bare)?;
    let cfg_path = broken_bare.join("config");
    fs::remove_file(&cfg_path)?;
    fs::create_dir_all(&cfg_path)?;

    let err = finalize_cloned_bare_repo(&broken_bare);
    assert!(matches!(err, Err(GitRepoError::UnsafeConfigFile { .. })));
    assert!(!broken_bare.exists());
    Ok(())
}

#[test]
fn bare_clone_initialization_handles_head_prefix_branches_without_df_conflict()
-> Result<(), GitRepoTestError> {
    let dir = TempDir::new("beamshift-git-clone-head-prefix")?;
    let remote = dir.path.join("remote-src");
    fs::create_dir_all(&remote)?;

    let run_in = |cwd: &Path, args: &[&str]| -> Result<(), GitRepoTestError> {
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(cwd)
            .args(args)
            .output()?;
        if !out.status.success() {
            return Err(GitRepoTestError::CommandFailed(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ));
        }
        Ok(())
    };

    run_in(&remote, &["init", "-b", "main"])?;
    fs::write(remote.join("README.md"), "main\n")?;
    run_in(&remote, &["add", "README.md"])?;
    run_in(
        &remote,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "main commit",
        ],
    )?;
    run_in(&remote, &["checkout", "-b", "HEAD/feature"])?;
    fs::write(remote.join("feat.txt"), "head prefix branch\n")?;
    run_in(&remote, &["add", "feat.txt"])?;
    run_in(
        &remote,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "head prefix commit",
        ],
    )?;
    run_in(&remote, &["checkout", "main"])?;

    let remote_bare = dir.path.join("remote-bare.git");
    clone_local_remote_bare(&remote, &remote_bare)?;

    let data_dir = dir.path.join("data");
    let project_id = ProjectId::new("proj-head-prefix");
    let bare_path = data_dir
        .join("repos")
        .join(format!("{}.git", project_id.as_str()));
    clone_local_remote_bare(&remote_bare, &bare_path)?;

    let finalized = finalize_cloned_bare_repo(&bare_path)?;
    assert!(finalized.is_dir());
    assert_eq!(
        run_git(&finalized, &["rev-parse", "refs/remotes/origin/main"])?,
        run_git(&finalized, &["rev-parse", "refs/heads/main"])?
    );
    assert_eq!(
        run_git(
            &finalized,
            &["rev-parse", "refs/remotes/origin/HEAD/feature"]
        )?,
        run_git(&finalized, &["rev-parse", "refs/heads/HEAD/feature"])?
    );
    assert!(run_git(&finalized, &["symbolic-ref", "refs/remotes/origin/HEAD"]).is_err());
    assert_eq!(
        run_git(&finalized, &["config", "--get", "branch.main.remote"])?,
        "origin"
    );
    assert_eq!(
        run_git(&finalized, &["config", "--get", "branch.main.merge"])?,
        "refs/heads/main"
    );

    let wt_id = WorktreeId::new("wt-primary");
    let worktree = create_worktree(&data_dir, &finalized, &project_id, &wt_id, "main")?;
    let status = session_git::read_status(&worktree.path, true)
        .map_err(|err| GitRepoTestError::CommandFailed(err.to_string()))?;
    let repo = status
        .as_repo()
        .ok_or_else(|| GitRepoTestError::CommandFailed(String::from("expected git repo")))?;
    assert_eq!(
        repo.head,
        GitHeadState::Branch {
            name: String::from("main"),
            upstream: Some(String::from("origin/main")),
            ahead: 0,
            behind: 0,
        }
    );
    Ok(())
}

#[test]
fn bare_clone_initialization_survives_for_each_ref_output_cap_truncation()
-> Result<(), GitRepoTestError> {
    use std::fmt::Write as _;

    let dir = TempDir::new("beamshift-git-clone-ref-cap")?;
    let project_id = ProjectId::new("proj-ref-cap");
    let bare_path = init_bare_repo(&dir.path, &project_id, "zzz-default")?;
    let default_oid = run_git(&bare_path, &["rev-parse", "refs/heads/zzz-default"])?;

    let seg = "a".repeat(200);
    let prefix = format!("pad/{seg}/{seg}/{seg}/{seg}");
    let mut packed_refs = String::from("# pack-refs with: peeled fully-peeled sorted\n");
    for idx in 0..5_500_u32 {
        writeln!(packed_refs, "{default_oid} refs/heads/{prefix}/b{idx:05}")?;
    }
    writeln!(packed_refs, "{default_oid} refs/heads/zzz-default")?;
    fs::write(bare_path.join("packed-refs"), packed_refs)?;

    let finalized = finalize_cloned_bare_repo(&bare_path)?;
    assert!(finalized.is_dir());
    assert_eq!(
        run_git(
            &finalized,
            &["rev-parse", "refs/remotes/origin/zzz-default"]
        )?,
        default_oid
    );
    assert_eq!(
        run_git(
            &finalized,
            &["rev-parse", &format!("refs/remotes/origin/{prefix}/b00000")]
        )?,
        default_oid
    );
    assert_eq!(
        run_git(&finalized, &["symbolic-ref", "refs/remotes/origin/HEAD"])?,
        "refs/remotes/origin/zzz-default"
    );
    assert_eq!(
        run_git(
            &finalized,
            &["config", "--get", "branch.zzz-default.remote"]
        )?,
        "origin"
    );
    assert_eq!(
        run_git(&finalized, &["config", "--get", "branch.zzz-default.merge"])?,
        "refs/heads/zzz-default"
    );
    Ok(())
}
