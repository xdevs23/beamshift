// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use axum::http::StatusCode;
use beamshift_core::project::{NewProject, Project, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::{SqliteStore, StoreError};
use uuid::Uuid;

use super::{
    SessionWorktreeRollback, create_worktree_blocking, delete_worktree_blocking,
    map_git_repo_error, resolve_or_create_for_session_blocking,
    rollback_created_session_worktree_blocking,
};
use crate::api::ApiError;
use crate::git_repos::{self, GitRepoError};

#[derive(Debug)]
enum WorktreeApiTestError {
    Io(io::Error),
    Store(StoreError),
    Git(GitRepoError),
    Api {
        status: StatusCode,
        code: &'static str,
    },
    ExpectedFailure(&'static str),
    GitCommandFailed(String),
}

impl fmt::Display for WorktreeApiTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Git(err) => err.fmt(formatter),
            Self::Api { status, code } => write!(formatter, "{status}: {code}"),
            Self::ExpectedFailure(reason) => formatter.write_str(reason),
            Self::GitCommandFailed(stderr) => formatter.write_str(stderr),
        }
    }
}

impl Error for WorktreeApiTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Git(err) => Some(err),
            Self::Api { .. } | Self::ExpectedFailure(_) | Self::GitCommandFailed(_) => None,
        }
    }
}

impl From<io::Error> for WorktreeApiTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for WorktreeApiTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<GitRepoError> for WorktreeApiTestError {
    fn from(err: GitRepoError) -> Self {
        Self::Git(err)
    }
}

impl From<ApiError> for WorktreeApiTestError {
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

fn run_git(bare_repo: &Path, args: &[&str]) -> Result<String, WorktreeApiTestError> {
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("--git-dir")
        .arg(bare_repo)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(WorktreeApiTestError::GitCommandFailed(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn branch_ref_exists(bare_repo: &Path, branch: &str) -> Result<bool, WorktreeApiTestError> {
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("--git-dir")
        .arg(bare_repo)
        .args([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ])
        .output()?;
    Ok(output.status.success())
}

fn set_worktree_updated_at(
    store: &SqliteStore,
    worktree_id: &WorktreeId,
    updated_at: i64,
) -> Result<(), WorktreeApiTestError> {
    let id = worktree_id.as_str().to_owned();
    let updated = store.transact(move |tx| {
        tx.execute(
            "UPDATE project_worktrees SET updated_at = ?2 WHERE id = ?1;",
            (id, updated_at),
        )
        .map_err(|source| StoreError::Query {
            operation: "update test worktree timestamp",
            source,
        })
    })?;
    assert_eq!(updated, 1);
    Ok(())
}

fn setup_managed_project(
    dir: &TempDir,
    branch: &str,
    with_primary: bool,
) -> Result<(SqliteStore, Project), WorktreeApiTestError> {
    let store = SqliteStore::open(&dir.path)?;
    let project_id = ProjectId::new(format!("proj-{}", Uuid::new_v4()));
    let bare = git_repos::init_bare_repo(&dir.path, &project_id, branch)?;
    let root_path = git_repos::path_to_utf8(&bare)?;
    let project = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Managed"),
        root_path,
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: None,
    })?;
    if with_primary {
        let wt_id = WorktreeId::new("wt-primary");
        let created = git_repos::create_worktree(&dir.path, &bare, &project_id, &wt_id, branch)?;
        let wt_path = git_repos::path_to_utf8(&created.path)?;
        let inserted = store.create_worktree(&NewProjectWorktree {
            id: wt_id,
            project_id,
            name: branch.to_owned(),
            branch: Some(branch.to_owned()),
            path: wt_path,
            is_primary: true,
        })?;
        assert!(inserted.is_primary);
    }
    Ok((store, project))
}

#[test]
fn delete_worktree_protects_primary_and_allows_secondary() -> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-delete")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;

    let primary_err = delete_worktree_blocking(
        &dir.path,
        &store,
        &project.id,
        &WorktreeId::new("wt-primary"),
        &[],
        &std::collections::HashSet::new(),
        true,
    );
    let Err(err) = primary_err else {
        return Err(WorktreeApiTestError::ExpectedFailure(
            "expected primary worktree deletion to fail",
        ));
    };
    assert_eq!(err.status_code(), StatusCode::CONFLICT);
    assert_eq!(err.error_code(), "primary_worktree_protected");

    let secondary = resolve_or_create_for_session_blocking(
        &dir.path,
        &store,
        &project,
        None,
        Some("feat/temp"),
        false,
    )?;
    assert!(!secondary.worktree.is_primary);
    assert!(secondary.rollback.is_some());

    delete_worktree_blocking(
        &dir.path,
        &store,
        &project.id,
        &secondary.worktree.id,
        &[],
        &std::collections::HashSet::new(),
        false,
    )?;
    assert_eq!(store.get_worktree(&secondary.worktree.id)?, None);
    Ok(())
}

#[test]
fn resolve_session_reuses_primary_and_most_recent_and_creates_only_when_explicit()
-> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-session")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;

    let implicit =
        resolve_or_create_for_session_blocking(&dir.path, &store, &project, None, None, false)?;
    assert_eq!(implicit.worktree.id, WorktreeId::new("wt-primary"));
    assert!(implicit.rollback.is_none());
    assert_eq!(store.list_worktrees(&project.id)?.len(), 1);

    let conflict = resolve_or_create_for_session_blocking(
        &dir.path,
        &store,
        &project,
        Some("wt-primary"),
        None,
        true,
    );
    let Err(conflict_err) = conflict else {
        return Err(WorktreeApiTestError::ExpectedFailure(
            "expected conflicting worktree options to fail",
        ));
    };
    assert_eq!(conflict_err.status_code(), StatusCode::BAD_REQUEST);
    assert_eq!(conflict_err.error_code(), "conflicting_worktree_options");

    let explicit_auto =
        resolve_or_create_for_session_blocking(&dir.path, &store, &project, None, None, true)?;
    assert!(!explicit_auto.worktree.is_primary);
    assert!(explicit_auto.rollback.is_some());
    assert!(
        explicit_auto
            .worktree
            .branch
            .as_deref()
            .is_some_and(|branch| branch.starts_with("session/"))
    );

    set_worktree_updated_at(&store, &explicit_auto.worktree.id, i64::MAX - 10)?;

    let next_implicit =
        resolve_or_create_for_session_blocking(&dir.path, &store, &project, None, None, false)?;
    assert_eq!(next_implicit.worktree.id, explicit_auto.worktree.id);
    assert!(next_implicit.rollback.is_none());
    Ok(())
}

#[test]
fn resolve_session_creates_default_branch_primary_for_legacy_project_without_worktrees()
-> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-legacy")?;
    let (store, project) = setup_managed_project(&dir, "trunk", false)?;
    assert!(store.list_worktrees(&project.id)?.is_empty());

    let resolved =
        resolve_or_create_for_session_blocking(&dir.path, &store, &project, None, None, false)?;
    assert!(resolved.worktree.is_primary);
    assert_eq!(resolved.worktree.branch.as_deref(), Some("trunk"));
    assert_eq!(resolved.worktree.name, "trunk");
    assert!(
        resolved
            .rollback
            .as_ref()
            .is_some_and(|rb| rb.created_branch.is_none())
    );

    let checked_out_err = map_git_repo_error(&GitRepoError::BranchAlreadyCheckedOut {
        branch: String::from("trunk"),
    });
    assert_eq!(checked_out_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(checked_out_err.error_code(), "branch_already_checked_out");
    Ok(())
}

#[test]
fn resolve_session_heals_missing_primary_on_implicit_and_explicit_launch()
-> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-heal-primary")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;
    let bare = Path::new(&project.root_path);
    let primary_id = WorktreeId::new("wt-primary");
    let primary = store
        .get_worktree(&primary_id)?
        .ok_or(WorktreeApiTestError::ExpectedFailure(
            "expected primary worktree row",
        ))?;

    fs::remove_dir_all(&primary.path)?;
    assert!(!Path::new(&primary.path).exists());

    let healed_implicit =
        resolve_or_create_for_session_blocking(&dir.path, &store, &project, None, None, false)?;
    assert_eq!(healed_implicit.worktree.id, primary_id);
    assert!(healed_implicit.worktree.is_primary);
    assert!(healed_implicit.rollback.is_none());
    assert!(Path::new(&healed_implicit.worktree.path).is_dir());
    let state = git_repos::inspect_worktree(bare, &primary_id, Path::new(&primary.path));
    assert!(state.exists);
    assert_eq!(state.current_branch.as_deref(), Some("main"));

    let secondary = resolve_or_create_for_session_blocking(
        &dir.path,
        &store,
        &project,
        None,
        Some("feat/other"),
        false,
    )?;
    set_worktree_updated_at(&store, &primary_id, 100)?;
    set_worktree_updated_at(&store, &secondary.worktree.id, 200)?;

    fs::remove_dir_all(&primary.path)?;
    assert!(!Path::new(&primary.path).exists());

    let picks_newer_secondary =
        resolve_or_create_for_session_blocking(&dir.path, &store, &project, None, None, false)?;
    assert_eq!(picks_newer_secondary.worktree.id, secondary.worktree.id);
    assert!(!Path::new(&primary.path).exists());

    let healed_explicit = resolve_or_create_for_session_blocking(
        &dir.path,
        &store,
        &project,
        Some(primary_id.as_str()),
        None,
        false,
    )?;
    assert_eq!(healed_explicit.worktree.id, primary_id);
    assert!(healed_explicit.rollback.is_none());
    assert!(Path::new(&primary.path).is_dir());

    fs::remove_dir_all(&secondary.worktree.path)?;
    let missing_secondary = resolve_or_create_for_session_blocking(
        &dir.path,
        &store,
        &project,
        Some(secondary.worktree.id.as_str()),
        None,
        false,
    );
    let Err(missing_err) = missing_secondary else {
        return Err(WorktreeApiTestError::ExpectedFailure(
            "expected missing secondary worktree to fail with 404",
        ));
    };
    assert_eq!(missing_err.status_code(), StatusCode::NOT_FOUND);
    assert_eq!(missing_err.error_code(), "worktree_missing_on_disk");

    Ok(())
}

#[test]
fn resolve_session_keeps_legacy_non_primary_worktree_selection() -> Result<(), WorktreeApiTestError>
{
    let dir = TempDir::new("beamshift-wt-legacy-existing")?;
    let (store, project) = setup_managed_project(&dir, "main", false)?;
    let legacy_wt = resolve_or_create_for_session_blocking(
        &dir.path,
        &store,
        &project,
        None,
        Some("session/legacy"),
        false,
    )?;
    assert!(!legacy_wt.worktree.is_primary);

    let reused =
        resolve_or_create_for_session_blocking(&dir.path, &store, &project, None, None, false)?;
    assert_eq!(reused.worktree.id, legacy_wt.worktree.id);
    assert!(!reused.worktree.is_primary);
    assert!(reused.rollback.is_none());
    Ok(())
}

#[test]
fn rollback_paths_preserve_preexisting_branch_and_avoid_orphaning_rows()
-> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-rollback")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;
    let bare = Path::new(&project.root_path);
    let backend = crate::git_repos::ProjectWorktreeBackend::SingleGit(bare.to_path_buf());

    let head_oid = run_git(bare, &["rev-parse", "refs/heads/main"])?;
    let created_ref = run_git(
        bare,
        &["update-ref", "refs/heads/feat/preexisting", &head_oid],
    )?;
    drop(created_ref);
    assert!(branch_ref_exists(bare, "feat/preexisting")?);

    let db_fail = create_worktree_blocking(
        &dir.path,
        &store,
        &project,
        &backend,
        super::CreateWorktreeSpec {
            raw_name: None,
            raw_branch: Some("feat/preexisting"),
            repo_paths: &[],
            is_primary: true,
        },
    );
    let Err(db_err) = db_fail else {
        return Err(WorktreeApiTestError::ExpectedFailure(
            "expected duplicate primary insert to fail",
        ));
    };
    assert_eq!(db_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(db_err.error_code(), "primary_worktree_already_exists");
    assert!(branch_ref_exists(bare, "feat/preexisting")?);

    let attached = resolve_or_create_for_session_blocking(
        &dir.path,
        &store,
        &project,
        None,
        Some("feat/preexisting"),
        false,
    )?;
    let attach_rollback = attached
        .rollback
        .ok_or(WorktreeApiTestError::ExpectedFailure(
            "expected rollback payload",
        ))?;
    assert_eq!(attach_rollback.created_branch, None);

    rollback_created_session_worktree_blocking(
        &dir.path,
        &backend,
        &project.id,
        &store,
        &attach_rollback,
    );
    assert!(!Path::new(&attach_rollback.path).exists());
    assert_eq!(store.get_worktree(&attach_rollback.worktree_id)?, None);
    assert!(branch_ref_exists(bare, "feat/preexisting")?);

    let created_new = resolve_or_create_for_session_blocking(
        &dir.path,
        &store,
        &project,
        None,
        Some("feat/ephemeral"),
        false,
    )?;
    let new_rollback = created_new
        .rollback
        .ok_or(WorktreeApiTestError::ExpectedFailure(
            "expected rollback payload",
        ))?;
    assert_eq!(
        new_rollback.created_branch.as_deref(),
        Some("feat/ephemeral")
    );
    rollback_created_session_worktree_blocking(
        &dir.path,
        &backend,
        &project.id,
        &store,
        &new_rollback,
    );
    assert!(!Path::new(&new_rollback.path).exists());
    assert_eq!(store.get_worktree(&new_rollback.worktree_id)?, None);
    assert!(!branch_ref_exists(bare, "feat/ephemeral")?);

    let keep_row = resolve_or_create_for_session_blocking(
        &dir.path,
        &store,
        &project,
        None,
        Some("feat/stuck"),
        false,
    )?;
    let stuck_rollback = keep_row
        .rollback
        .ok_or(WorktreeApiTestError::ExpectedFailure(
            "expected rollback payload",
        ))?;
    assert_bogus_bare_rollback_preserves_row(&dir.path, &project.id, &store, &stuck_rollback);
    Ok(())
}

fn assert_bogus_bare_rollback_preserves_row(
    data_dir: &Path,
    project_id: &ProjectId,
    store: &SqliteStore,
    stuck_rollback: &SessionWorktreeRollback,
) {
    let bogus_backend =
        crate::git_repos::ProjectWorktreeBackend::SingleGit(data_dir.join("repos/missing.git"));
    rollback_created_session_worktree_blocking(
        data_dir,
        &bogus_backend,
        project_id,
        store,
        &SessionWorktreeRollback {
            worktree_id: stuck_rollback.worktree_id.clone(),
            path: stuck_rollback.path.clone(),
            created_branch: stuck_rollback.created_branch.clone(),
        },
    );
    assert!(Path::new(&stuck_rollback.path).is_dir());
    assert!(
        store
            .get_worktree(&stuck_rollback.worktree_id)
            .ok()
            .flatten()
            .is_some()
    );
}

#[test]
fn delete_worktree_rejects_worktree_mounted_by_active_coding_vm() -> Result<(), WorktreeApiTestError>
{
    let dir = TempDir::new("beamshift-wt-active-coding")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;
    let secondary = resolve_or_create_for_session_blocking(
        &dir.path,
        &store,
        &project,
        None,
        Some("feat/live-coding"),
        false,
    )?;

    let mut active_coding_worktrees = std::collections::HashSet::new();
    assert!(active_coding_worktrees.insert(secondary.worktree.id.clone()));

    let outcome = delete_worktree_blocking(
        &dir.path,
        &store,
        &project.id,
        &secondary.worktree.id,
        &[],
        &active_coding_worktrees,
        true,
    );
    let Err(err) = outcome else {
        return Err(WorktreeApiTestError::ExpectedFailure(
            "expected active coding VM worktree deletion to fail",
        ));
    };
    assert_eq!(err.status_code(), StatusCode::CONFLICT);
    assert_eq!(err.error_code(), "worktree_in_use");
    assert!(store.get_worktree(&secondary.worktree.id)?.is_some());
    Ok(())
}
