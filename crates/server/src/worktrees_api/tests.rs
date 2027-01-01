// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use axum::http::StatusCode;
use beamshift_contracts::{ApiErrorDetails, PathConflictActionWire, PathConflictKindWire};
use beamshift_core::project::{NewProject, Project, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::{SqliteStore, StoreError};
use uuid::Uuid;

use super::{
    DeleteWorktreeOptions, SessionWorktreeRollback, create_worktree_blocking,
    delete_worktree_blocking, map_git_repo_error, resolve_or_create_for_session_blocking,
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
        DeleteWorktreeOptions {
            delete_files: true,
            force: true,
        },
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
        DeleteWorktreeOptions {
            delete_files: true,
            force: false,
        },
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

fn create_branch_worktree(
    data_dir: &Path,
    store: &SqliteStore,
    project: &Project,
    backend: &crate::git_repos::ProjectWorktreeBackend,
    branch: &str,
    on_conflict: Option<PathConflictActionWire>,
) -> Result<super::CreatedWorktreeRecord, ApiError> {
    create_branch_worktree_with_force(
        data_dir,
        store,
        project,
        backend,
        branch,
        on_conflict,
        false,
    )
}

fn create_branch_worktree_with_force(
    data_dir: &Path,
    store: &SqliteStore,
    project: &Project,
    backend: &crate::git_repos::ProjectWorktreeBackend,
    branch: &str,
    on_conflict: Option<PathConflictActionWire>,
    force: bool,
) -> Result<super::CreatedWorktreeRecord, ApiError> {
    let empty_coding = std::collections::HashSet::new();
    create_worktree_blocking(
        data_dir,
        store,
        project,
        backend,
        super::CreateWorktreeSpec {
            raw_name: None,
            raw_branch: Some(branch),
            repo_paths: &[],
            is_primary: false,
            on_conflict,
            force,
            live_tabs: &[],
            active_coding_worktrees: &empty_coding,
        },
    )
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

    let empty_coding = std::collections::HashSet::new();
    let db_fail_spec = super::CreateWorktreeSpec {
        raw_name: None,
        raw_branch: Some("feat/preexisting"),
        repo_paths: &[],
        is_primary: true,
        on_conflict: None,
        force: false,
        live_tabs: &[],
        active_coding_worktrees: &empty_coding,
    };
    let db_err = create_worktree_blocking(&dir.path, &store, &project, &backend, db_fail_spec)
        .err()
        .ok_or(WorktreeApiTestError::ExpectedFailure(
            "expected duplicate primary insert to fail",
        ))?;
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
        DeleteWorktreeOptions {
            delete_files: true,
            force: true,
        },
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

#[test]
fn delete_worktree_keeps_files_by_default_and_supports_reuse_conflict_flow()
-> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-keep-reuse")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;
    let bare = Path::new(&project.root_path);
    let backend = crate::git_repos::ProjectWorktreeBackend::SingleGit(bare.to_path_buf());
    let empty_coding = std::collections::HashSet::new();

    let created =
        create_branch_worktree(&dir.path, &store, &project, &backend, "feat/keep-me", None)?;
    let wt_path = PathBuf::from(&created.worktree.path);
    let dirty_file = wt_path.join("uncommitted.txt");
    fs::write(&dirty_file, "local work in progress\n")?;

    delete_worktree_blocking(
        &dir.path,
        &store,
        &project.id,
        &created.worktree.id,
        &[],
        &empty_coding,
        DeleteWorktreeOptions {
            delete_files: false,
            force: false,
        },
    )?;
    assert_eq!(store.get_worktree(&created.worktree.id)?, None);
    assert!(dirty_file.is_file());

    let conflict_err =
        create_branch_worktree(&dir.path, &store, &project, &backend, "feat/keep-me", None)
            .err()
            .ok_or(WorktreeApiTestError::ExpectedFailure(
                "expected path_already_exists conflict for kept worktree",
            ))?;
    let (conflict_status, conflict_body) = conflict_err.into_error_response();
    assert_eq!(conflict_status, StatusCode::CONFLICT);
    assert_eq!(conflict_body.code, "path_already_exists");
    let Some(ApiErrorDetails::PathConflict(details)) = conflict_body.details else {
        return Err(WorktreeApiTestError::ExpectedFailure(
            "expected structured PathConflict details",
        ));
    };
    assert_eq!(details.kind, PathConflictKindWire::ManagedWorktree);
    assert!(
        details
            .allowed_actions
            .contains(&PathConflictActionWire::Reuse)
    );
    assert!(
        details
            .allowed_actions
            .contains(&PathConflictActionWire::MoveAside)
    );
    assert!(
        details
            .allowed_actions
            .contains(&PathConflictActionWire::Delete)
    );

    let reused = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/keep-me",
        Some(PathConflictActionWire::Reuse),
    )?;
    assert_eq!(reused.worktree.id, created.worktree.id);
    assert_eq!(fs::read_to_string(&dirty_file)?, "local work in progress\n");

    let dirty_err = delete_worktree_blocking(
        &dir.path,
        &store,
        &project.id,
        &reused.worktree.id,
        &[],
        &empty_coding,
        DeleteWorktreeOptions {
            delete_files: true,
            force: false,
        },
    )
    .err()
    .ok_or(WorktreeApiTestError::ExpectedFailure(
        "expected dirty refusal when delete_files=true without force",
    ))?;
    assert_eq!(dirty_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(dirty_err.error_code(), "worktree_dirty");
    assert!(dirty_file.is_file());

    delete_worktree_blocking(
        &dir.path,
        &store,
        &project.id,
        &reused.worktree.id,
        &[],
        &empty_coding,
        DeleteWorktreeOptions {
            delete_files: true,
            force: true,
        },
    )?;
    assert!(!wt_path.exists());
    assert_eq!(store.get_worktree(&reused.worktree.id)?, None);
    Ok(())
}

#[test]
fn worktree_path_conflict_convert_preserves_files_and_rejects_disallowed_reuse()
-> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-convert")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;
    let bare = Path::new(&project.root_path);
    let backend = crate::git_repos::ProjectWorktreeBackend::SingleGit(bare.to_path_buf());
    let project_wt_dir = git_repos::prepare_project_worktrees_dir(&dir.path, &project.id)?;

    let convert_id = crate::worktree_conflicts::deterministic_worktree_id(&project.id, "feat/conv");
    let convert_dir = project_wt_dir.join(convert_id.as_str());
    fs::create_dir_all(convert_dir.join("nested"))?;
    fs::write(convert_dir.join("notes.txt"), "keep this note\n")?;
    fs::write(convert_dir.join("nested/data.txt"), "keep nested data\n")?;

    let conflict_err =
        create_branch_worktree(&dir.path, &store, &project, &backend, "feat/conv", None)
            .err()
            .ok_or(WorktreeApiTestError::ExpectedFailure(
                "expected path_already_exists for plain directory",
            ))?;
    let (conflict_status, conflict_body) = conflict_err.into_error_response();
    assert_eq!(conflict_status, StatusCode::CONFLICT);
    assert_eq!(conflict_body.code, "path_already_exists");
    let Some(ApiErrorDetails::PathConflict(details)) = conflict_body.details else {
        return Err(WorktreeApiTestError::ExpectedFailure(
            "expected PathConflict details",
        ));
    };
    assert_eq!(details.kind, PathConflictKindWire::NonEmptyDirectory);
    assert_eq!(
        details.allowed_actions,
        vec![
            PathConflictActionWire::Convert,
            PathConflictActionWire::MoveAside,
            PathConflictActionWire::Delete,
        ]
    );

    let disallowed_err = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/conv",
        Some(PathConflictActionWire::Reuse),
    )
    .err()
    .ok_or(WorktreeApiTestError::ExpectedFailure(
        "expected Reuse to be rejected for non-git folder",
    ))?;
    assert_eq!(disallowed_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(disallowed_err.error_code(), "conflict_action_not_allowed");

    let converted = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/conv",
        Some(PathConflictActionWire::Convert),
    )?;
    assert_eq!(
        fs::read_to_string(Path::new(&converted.worktree.path).join("notes.txt"))?,
        "keep this note\n"
    );
    assert_eq!(
        fs::read_to_string(Path::new(&converted.worktree.path).join("nested/data.txt"))?,
        "keep nested data\n"
    );
    let conv_state = git_repos::inspect_worktree(
        bare,
        &converted.worktree.id,
        Path::new(&converted.worktree.path),
    );
    assert!(conv_state.exists);
    assert_eq!(conv_state.current_branch.as_deref(), Some("feat/conv"));
    Ok(())
}

#[test]
fn worktree_path_conflict_move_aside_delete_and_symlink_safety() -> Result<(), WorktreeApiTestError>
{
    let dir = TempDir::new("beamshift-wt-move-delete")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;
    let bare = Path::new(&project.root_path);
    let backend = crate::git_repos::ProjectWorktreeBackend::SingleGit(bare.to_path_buf());
    let project_wt_dir = git_repos::prepare_project_worktrees_dir(&dir.path, &project.id)?;

    let move_id = crate::worktree_conflicts::deterministic_worktree_id(&project.id, "feat/move");
    let move_dir = project_wt_dir.join(move_id.as_str());
    fs::create_dir_all(&move_dir)?;
    fs::write(move_dir.join("backup.txt"), "important backup\n")?;

    let moved = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/move",
        Some(PathConflictActionWire::MoveAside),
    )?;
    let backup_path =
        moved
            .moved_aside_path
            .as_deref()
            .ok_or(WorktreeApiTestError::ExpectedFailure(
                "expected moved_aside_path",
            ))?;
    assert_eq!(
        fs::read_to_string(Path::new(backup_path).join("backup.txt"))?,
        "important backup\n"
    );
    assert!(!Path::new(&moved.worktree.path).join("backup.txt").exists());

    let replace_id =
        crate::worktree_conflicts::deterministic_worktree_id(&project.id, "feat/replace");
    let replace_dir = project_wt_dir.join(replace_id.as_str());
    fs::create_dir_all(&replace_dir)?;
    fs::write(replace_dir.join("discard.txt"), "gone\n")?;

    let replaced = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/replace",
        Some(PathConflictActionWire::Delete),
    )?;
    assert!(
        !Path::new(&replaced.worktree.path)
            .join("discard.txt")
            .exists()
    );
    assert!(Path::new(&replaced.worktree.path).join(".git").is_file());

    let outside = TempDir::new("beamshift-wt-outside-symlink")?;
    fs::write(outside.path.join("sentinel.txt"), "do not delete")?;
    let sym_id = crate::worktree_conflicts::deterministic_worktree_id(&project.id, "feat/symlink");
    std::os::unix::fs::symlink(&outside.path, project_wt_dir.join(sym_id.as_str()))?;
    let sym_err = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/symlink",
        Some(PathConflictActionWire::Delete),
    )
    .err()
    .ok_or(WorktreeApiTestError::ExpectedFailure(
        "expected symlink collision to fail closed",
    ))?;
    assert_eq!(sym_err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(outside.path.join("sentinel.txt").is_file());
    Ok(())
}

#[test]
fn reuse_refuses_symlinked_gitdir_without_writing_through_symlink()
-> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-reuse-symlink")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;
    let bare = Path::new(&project.root_path);
    let backend = crate::git_repos::ProjectWorktreeBackend::SingleGit(bare.to_path_buf());
    let empty_coding = std::collections::HashSet::new();

    let created = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/reuse-sym",
        None,
    )?;
    delete_worktree_blocking(
        &dir.path,
        &store,
        &project.id,
        &created.worktree.id,
        &[],
        &empty_coding,
        DeleteWorktreeOptions {
            delete_files: false,
            force: false,
        },
    )?;

    let victim = dir.path.join("victim.txt");
    fs::write(&victim, "original-secret\n")?;
    let admin_gitdir = bare
        .join("worktrees")
        .join(created.worktree.id.as_str())
        .join("gitdir");
    fs::remove_file(&admin_gitdir)?;
    std::os::unix::fs::symlink(&victim, &admin_gitdir)?;

    let err = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/reuse-sym",
        Some(PathConflictActionWire::Reuse),
    )
    .err()
    .ok_or(WorktreeApiTestError::ExpectedFailure(
        "expected symlinked gitdir to fail closed",
    ))?;
    assert_eq!(err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fs::read_to_string(&victim)?, "original-secret\n");
    Ok(())
}

#[test]
fn convert_preserves_all_symlinks_and_rolls_back_on_db_insert_failure()
-> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-convert-sym-rollback")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;
    let bare = Path::new(&project.root_path);
    let backend = crate::git_repos::ProjectWorktreeBackend::SingleGit(bare.to_path_buf());
    let project_wt_dir = git_repos::prepare_project_worktrees_dir(&dir.path, &project.id)?;

    let outside_target = dir.path.join("external-lib");
    fs::write(&outside_target, "external")?;

    let conv_id =
        crate::worktree_conflicts::deterministic_worktree_id(&project.id, "feat/conv-symlinks");
    let conv_dir = project_wt_dir.join(conv_id.as_str());
    fs::create_dir_all(&conv_dir)?;
    fs::write(conv_dir.join("user.txt"), "keep me\n")?;
    std::os::unix::fs::symlink(&outside_target, conv_dir.join("abs-link"))?;
    std::os::unix::fs::symlink("../escaping-target", conv_dir.join("rel-link"))?;

    let converted = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/conv-symlinks",
        Some(PathConflictActionWire::Convert),
    )?;
    let converted_path = Path::new(&converted.worktree.path);
    assert_eq!(
        fs::read_to_string(converted_path.join("user.txt"))?,
        "keep me\n"
    );
    assert_eq!(
        fs::read_link(converted_path.join("abs-link"))?,
        outside_target
    );
    assert_eq!(
        fs::read_link(converted_path.join("rel-link"))?,
        PathBuf::from("../escaping-target")
    );

    let rollback_id =
        crate::worktree_conflicts::deterministic_worktree_id(&project.id, "feat/conv-db-fail");
    let rollback_dir = project_wt_dir.join(rollback_id.as_str());
    fs::create_dir_all(&rollback_dir)?;
    fs::write(
        rollback_dir.join("precious.txt"),
        "must survive db failure\n",
    )?;
    let empty_coding = std::collections::HashSet::new();
    let db_fail_err = create_worktree_blocking(
        &dir.path,
        &store,
        &project,
        &backend,
        super::CreateWorktreeSpec {
            raw_name: None,
            raw_branch: Some("feat/conv-db-fail"),
            repo_paths: &[],
            is_primary: true,
            on_conflict: Some(PathConflictActionWire::Convert),
            force: false,
            live_tabs: &[],
            active_coding_worktrees: &empty_coding,
        },
    )
    .err()
    .ok_or(WorktreeApiTestError::ExpectedFailure(
        "expected duplicate primary insert failure during convert",
    ))?;
    assert_eq!(db_fail_err.error_code(), "primary_worktree_already_exists");
    assert_eq!(
        fs::read_to_string(rollback_dir.join("precious.txt"))?,
        "must survive db failure\n"
    );
    Ok(())
}

#[test]
fn move_aside_produces_independent_backup_and_delete_requires_force_when_dirty()
-> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-move-dirty")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;
    let bare = Path::new(&project.root_path);
    let backend = crate::git_repos::ProjectWorktreeBackend::SingleGit(bare.to_path_buf());
    let empty_coding = std::collections::HashSet::new();

    let first =
        create_branch_worktree(&dir.path, &store, &project, &backend, "feat/dirty-wt", None)?;
    let first_path = PathBuf::from(&first.worktree.path);
    fs::write(first_path.join("wip.txt"), "dirty work\n")?;
    delete_worktree_blocking(
        &dir.path,
        &store,
        &project.id,
        &first.worktree.id,
        &[],
        &empty_coding,
        DeleteWorktreeOptions {
            delete_files: false,
            force: false,
        },
    )?;

    let conflict_err =
        create_branch_worktree(&dir.path, &store, &project, &backend, "feat/dirty-wt", None)
            .err()
            .ok_or(WorktreeApiTestError::ExpectedFailure(
                "expected conflict on dirty kept worktree",
            ))?;
    let (_, conflict_body) = conflict_err.into_error_response();
    let Some(ApiErrorDetails::PathConflict(details)) = conflict_body.details else {
        return Err(WorktreeApiTestError::ExpectedFailure(
            "expected PathConflict details",
        ));
    };
    assert!(details.is_dirty);

    let no_force_del = create_branch_worktree_with_force(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/dirty-wt",
        Some(PathConflictActionWire::Delete),
        false,
    )
    .err()
    .ok_or(WorktreeApiTestError::ExpectedFailure(
        "expected dirty worktree delete conflict without force",
    ))?;
    assert_eq!(no_force_del.status_code(), StatusCode::CONFLICT);
    assert_eq!(no_force_del.error_code(), "worktree_dirty");
    assert!(first_path.join("wip.txt").is_file());

    let moved = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/dirty-wt",
        Some(PathConflictActionWire::MoveAside),
    )?;
    assert_ne!(moved.worktree.id, first.worktree.id);
    let backup = moved
        .moved_aside_path
        .as_deref()
        .ok_or(WorktreeApiTestError::ExpectedFailure(
            "expected moved_aside_path",
        ))?;
    let backup_dot_git = fs::read_to_string(Path::new(backup).join(".git"))?;
    let new_dot_git = fs::read_to_string(Path::new(&moved.worktree.path).join(".git"))?;
    assert_ne!(backup_dot_git.trim(), new_dot_git.trim());
    assert_eq!(
        fs::read_to_string(Path::new(backup).join("wip.txt"))?,
        "dirty work\n"
    );
    Ok(())
}

#[test]
fn force_delete_replaces_dirty_worktree_and_conflict_refuses_registered_project_path()
-> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-force-and-proj")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;
    let bare = Path::new(&project.root_path);
    let backend = crate::git_repos::ProjectWorktreeBackend::SingleGit(bare.to_path_buf());
    let empty_coding = std::collections::HashSet::new();

    let second = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/force-del",
        None,
    )?;
    let second_path = PathBuf::from(&second.worktree.path);
    fs::write(second_path.join("wip2.txt"), "discardable\n")?;
    delete_worktree_blocking(
        &dir.path,
        &store,
        &project.id,
        &second.worktree.id,
        &[],
        &empty_coding,
        DeleteWorktreeOptions {
            delete_files: false,
            force: false,
        },
    )?;

    let forced = create_branch_worktree_with_force(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/force-del",
        Some(PathConflictActionWire::Delete),
        true,
    )?;
    assert!(!Path::new(&forced.worktree.path).join("wip2.txt").exists());

    let adopted_branch = "feat/adopted-conflict";
    let adopted_id =
        crate::worktree_conflicts::deterministic_worktree_id(&project.id, adopted_branch);
    let adopted_dir =
        git_repos::prepare_project_worktrees_dir(&dir.path, &project.id)?.join(adopted_id.as_str());
    fs::create_dir_all(&adopted_dir)?;
    let other_proj = store.create_project(&NewProject {
        id: ProjectId::new("proj-conflict-owner"),
        name: String::from("Other Owner"),
        root_path: adopted_dir.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(other_proj.id.as_str(), "proj-conflict-owner");
    let project_use_err = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        adopted_branch,
        Some(PathConflictActionWire::Delete),
    )
    .err()
    .ok_or(WorktreeApiTestError::ExpectedFailure(
        "expected path_in_use_by_project refusal",
    ))?;
    assert_eq!(project_use_err.status_code(), StatusCode::CONFLICT);
    assert_eq!(project_use_err.error_code(), "path_in_use_by_project");
    assert!(adopted_dir.is_dir());
    Ok(())
}

fn setup_repo_manifest_project(
    dir: &TempDir,
    store: &SqliteStore,
    project_id: &str,
) -> Result<(Project, crate::git_repos::ProjectWorktreeBackend), WorktreeApiTestError> {
    let repo_root = dir.path.join(format!("manifest-{project_id}"));
    fs::create_dir_all(repo_root.join(".repo/manifests"))?;
    fs::create_dir_all(repo_root.join(".repo/projects"))?;
    fs::create_dir_all(repo_root.join("app"))?;

    let init_app = std::process::Command::new("git")
        .args(["init", "-b", "main"])
        .arg(repo_root.join("app"))
        .output()?;
    assert!(init_app.status.success());
    fs::write(repo_root.join("app/hello.txt"), "hello repo\n")?;
    let add_app = std::process::Command::new("git")
        .arg("-C")
        .arg(repo_root.join("app"))
        .args(["add", "."])
        .output()?;
    assert!(add_app.status.success());
    let commit_app = std::process::Command::new("git")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .arg("-C")
        .arg(repo_root.join("app"))
        .args(["commit", "-m", "init"])
        .output()?;
    assert!(commit_app.status.success());

    fs::write(
        repo_root.join(".repo/manifest.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<manifest>
  <remote name="origin" fetch="https://example.invalid/" />
  <default remote="origin" revision="main" />
  <project name="app" path="app" />
</manifest>
"#,
    )?;
    let project = store.create_project(&NewProject {
        id: ProjectId::new(project_id),
        name: String::from("Repo WS"),
        root_path: repo_root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    Ok((
        project,
        crate::git_repos::ProjectWorktreeBackend::RepoManifest(repo_root),
    ))
}

#[test]
fn repo_manifest_move_aside_and_convert_guards_work_cleanly() -> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-repo-conflicts")?;
    let store = SqliteStore::open(&dir.path)?;
    let (project, backend) = setup_repo_manifest_project(&dir, &store, "proj-repo-ws")?;
    let empty_coding = std::collections::HashSet::new();

    let first = create_branch_worktree(&dir.path, &store, &project, &backend, "feat/repo-a", None)?;
    let first_path = PathBuf::from(&first.worktree.path);
    fs::write(first_path.join("app/kept.txt"), "kept repo change\n")?;
    delete_worktree_blocking(
        &dir.path,
        &store,
        &project.id,
        &first.worktree.id,
        &[],
        &empty_coding,
        DeleteWorktreeOptions {
            delete_files: false,
            force: false,
        },
    )?;

    let moved = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/repo-a",
        Some(PathConflictActionWire::MoveAside),
    )?;
    assert_ne!(moved.worktree.id, first.worktree.id);
    let backup = moved
        .moved_aside_path
        .as_deref()
        .ok_or(WorktreeApiTestError::ExpectedFailure(
            "expected moved_aside_path for .repo worktree",
        ))?;
    assert_eq!(
        fs::read_to_string(Path::new(backup).join("app/kept.txt"))?,
        "kept repo change\n"
    );
    assert!(
        Path::new(&moved.worktree.path)
            .join("app/hello.txt")
            .is_file()
    );

    let foreign_repo_id =
        crate::worktree_conflicts::deterministic_worktree_id(&project.id, "feat/foreign-repo");
    let foreign_dir = git_repos::prepare_project_worktrees_dir(&dir.path, &project.id)?
        .join(foreign_repo_id.as_str());
    fs::create_dir_all(foreign_dir.join(".repo"))?;
    let foreign_err = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/foreign-repo",
        None,
    )
    .err()
    .ok_or(WorktreeApiTestError::ExpectedFailure(
        "expected conflict on foreign .repo dir",
    ))?;
    let (_, foreign_body) = foreign_err.into_error_response();
    let Some(ApiErrorDetails::PathConflict(foreign_details)) = foreign_body.details else {
        return Err(WorktreeApiTestError::ExpectedFailure(
            "expected PathConflict details",
        ));
    };
    assert!(
        !foreign_details
            .allowed_actions
            .contains(&PathConflictActionWire::Convert)
    );
    Ok(())
}

#[test]
fn convert_rolls_back_on_merge_failure_and_id_collision_disambiguates()
-> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-convert-rollback")?;
    let (store, project) = setup_managed_project(&dir, "main", true)?;
    let bare = Path::new(&project.root_path);
    let backend = crate::git_repos::ProjectWorktreeBackend::SingleGit(bare.to_path_buf());
    let project_wt_dir = git_repos::prepare_project_worktrees_dir(&dir.path, &project.id)?;

    let conv_id =
        crate::worktree_conflicts::deterministic_worktree_id(&project.id, "feat/merge-fail");
    let conv_dir = project_wt_dir.join(conv_id.as_str());
    fs::create_dir_all(&conv_dir)?;
    fs::write(conv_dir.join("keep.txt"), "must survive merge failure\n")?;
    let [b0, b1, b2, b3, ..] = *uuid::Uuid::new_v4().as_bytes();
    let short_sock = std::env::temp_dir().join(format!("bs-s-{b0:02x}{b1:02x}{b2:02x}{b3:02x}"));
    let listener = std::os::unix::net::UnixListener::bind(&short_sock)?;
    fs::rename(&short_sock, conv_dir.join("unreadable.sock"))?;

    let merge_err = create_branch_worktree(
        &dir.path,
        &store,
        &project,
        &backend,
        "feat/merge-fail",
        Some(PathConflictActionWire::Convert),
    )
    .err()
    .ok_or(WorktreeApiTestError::ExpectedFailure(
        "expected convert merge to fail on unix socket entry",
    ))?;
    drop(listener);
    assert_eq!(merge_err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        fs::read_to_string(conv_dir.join("keep.txt"))?,
        "must survive merge failure\n"
    );
    assert!(!branch_ref_exists(bare, "feat/merge-fail")?);

    let colliding_branch = "feat/id-collision";
    let base_id =
        crate::worktree_conflicts::deterministic_worktree_id(&project.id, colliding_branch);
    let synthetic_tracked = vec![beamshift_core::worktree::ProjectWorktree {
        id: base_id.clone(),
        project_id: project.id.clone(),
        name: String::from("other"),
        branch: Some(String::from("feat/other-branch")),
        path: String::from("/tmp/other"),
        is_primary: false,
        created_at: 0,
        updated_at: 0,
    }];
    let disambiguated = crate::worktree_conflicts::resolve_non_colliding_worktree_id(
        &project.id,
        colliding_branch,
        &synthetic_tracked,
    );
    assert_ne!(disambiguated, base_id);
    Ok(())
}

#[test]
fn move_aside_rolls_back_rename_when_creation_fails() -> Result<(), WorktreeApiTestError> {
    let dir = TempDir::new("beamshift-wt-move-rollback")?;
    let store = SqliteStore::open(&dir.path)?;
    let broken_repo_root = dir.path.join("broken-manifest-ws");
    fs::create_dir_all(broken_repo_root.join(".repo/manifests"))?;
    fs::create_dir_all(broken_repo_root.join("badapp/.git"))?;
    fs::write(
        broken_repo_root.join(".repo/manifest.xml"),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<manifest>
  <remote name="origin" fetch="https://example.invalid/" />
  <default remote="origin" revision="main" />
  <project name="badapp" path="badapp" />
</manifest>
"#,
    )?;
    let broken_proj = store.create_project(&NewProject {
        id: ProjectId::new("proj-broken-move"),
        name: String::from("Broken Repo"),
        root_path: broken_repo_root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    let broken_backend = crate::git_repos::ProjectWorktreeBackend::RepoManifest(broken_repo_root);
    let broken_wt_dir = git_repos::prepare_project_worktrees_dir(&dir.path, &broken_proj.id)?;
    let move_id =
        crate::worktree_conflicts::deterministic_worktree_id(&broken_proj.id, "feat/move-fail");
    let move_dir = broken_wt_dir.join(move_id.as_str());
    fs::create_dir_all(&move_dir)?;
    fs::write(move_dir.join("original.txt"), "restored on rollback\n")?;

    let move_err = create_branch_worktree(
        &dir.path,
        &store,
        &broken_proj,
        &broken_backend,
        "feat/move-fail",
        Some(PathConflictActionWire::MoveAside),
    )
    .err()
    .ok_or(WorktreeApiTestError::ExpectedFailure(
        "expected move aside to fail when broken subrepo worktree add fails",
    ))?;
    assert_eq!(move_err.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        fs::read_to_string(move_dir.join("original.txt"))?,
        "restored on rollback\n"
    );
    Ok(())
}
