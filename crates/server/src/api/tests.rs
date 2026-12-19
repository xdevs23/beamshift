// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::http::StatusCode;
use beamshift_confined_fs::resolve_or_keep;
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_daemon_protocol::client::DaemonClientError;
use beamshift_daemon_protocol::protocol::DaemonErrorWire;
use beamshift_store::{SqliteStore, StoreError};
use uuid::Uuid;

use super::{
    ApiError, create_init_git_project_blocking, persist_managed_project,
    persist_managed_project_with_worktree_id,
};
use crate::git_repos::{self, GitRepoError};
use crate::scratch_cleanup::ScratchCleanup;

#[derive(Debug)]
enum ApiTestError {
    Io(io::Error),
    Store(StoreError),
    Git(GitRepoError),
    Api {
        status: StatusCode,
        code: &'static str,
    },
    GitCommandFailed {
        stderr: String,
    },
}

impl fmt::Display for ApiTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Git(err) => err.fmt(formatter),
            Self::Api { status, code } => write!(formatter, "{status}: {code}"),
            Self::GitCommandFailed { stderr } => formatter.write_str(stderr),
        }
    }
}

impl Error for ApiTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Git(err) => Some(err),
            Self::Api { .. } | Self::GitCommandFailed { .. } => None,
        }
    }
}

impl From<io::Error> for ApiTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for ApiTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<GitRepoError> for ApiTestError {
    fn from(err: GitRepoError) -> Self {
        Self::Git(err)
    }
}

impl From<ApiError> for ApiTestError {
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

fn run_git_ok(args: &[&str]) -> Result<(), ApiTestError> {
    let output = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(ApiTestError::GitCommandFailed {
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(())
}

#[test]
fn from_daemon_maps_unknown_error_to_internal_server_error() {
    let err = DaemonClientError::Daemon(DaemonErrorWire::Unknown {
        variant: String::from("FutureFailure"),
    });
    let api_error = ApiError::from_daemon(&err);
    assert_eq!(api_error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(api_error.code, "internal_error");
}

#[test]
fn from_daemon_maps_unsupported_error_to_service_unavailable() {
    let err = DaemonClientError::Daemon(DaemonErrorWire::Unsupported {
        operation: String::from("FutureRpc"),
    });
    let api_error = ApiError::from_daemon(&err);
    assert_eq!(api_error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(api_error.code, "daemon_operation_unsupported");
}

#[test]
fn init_git_project_creates_primary_default_branch_worktree() -> Result<(), ApiTestError> {
    let dir = TempDir::new("beamshift-api-init-git")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let cleanup = ScratchCleanup::new(Arc::clone(&store));

    let project = create_init_git_project_blocking(
        &cleanup,
        &dir.path,
        String::from("Ledger"),
        Some("develop"),
    )?;
    let worktrees = store.list_worktrees(&project.id)?;
    assert_eq!(worktrees.len(), 1);
    let primary = &worktrees[0];
    assert!(primary.is_primary);
    assert_eq!(primary.name, "develop");
    assert_eq!(primary.branch.as_deref(), Some("develop"));
    assert!(Path::new(&primary.path).is_dir());

    let state = git_repos::inspect_worktree(
        Path::new(&project.root_path),
        &primary.id,
        Path::new(&primary.path),
    );
    assert_eq!(state.current_branch.as_deref(), Some("develop"));
    assert!(!state.dirty);
    assert_eq!(
        store.get_primary_worktree(&project.id)?,
        Some(primary.clone())
    );
    Ok(())
}

#[test]
fn persist_managed_project_supports_cloned_empty_remote_and_rolls_back_on_failure()
-> Result<(), ApiTestError> {
    let dir = TempDir::new("beamshift-api-clone-rollback")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let cleanup = ScratchCleanup::new(Arc::clone(&store));

    let empty_remote = dir.path.join("empty-remote.git");
    let empty_remote_str = empty_remote.to_string_lossy().into_owned();
    run_git_ok(&[
        "init",
        "--bare",
        "--initial-branch=trunk",
        &empty_remote_str,
    ])?;

    let cloned_id = ProjectId::new("proj-empty-clone");
    let bare_path = dir.path.join("repos").join("proj-empty-clone.git");
    fs::create_dir_all(dir.path.join("repos"))?;
    let bare_path_str = bare_path.to_string_lossy().into_owned();
    run_git_ok(&["clone", "--bare", &empty_remote_str, &bare_path_str])?;

    let branch = git_repos::read_default_branch(&bare_path)?;
    assert_eq!(branch, "trunk");
    let input = NewProject {
        id: cloned_id.clone(),
        name: String::from("Empty Clone"),
        root_path: git_repos::path_to_utf8(&bare_path)?,
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: Some(String::from("https://example.invalid/org/empty.git")),
    };
    let created = persist_managed_project(&cleanup, &dir.path, &input, &branch)?;
    let primary = store.get_primary_worktree(&created.id)?;
    assert!(primary.as_ref().is_some_and(|wt| {
        wt.is_primary && wt.branch.as_deref() == Some("trunk") && Path::new(&wt.path).is_dir()
    }));

    let fail_id = ProjectId::new("proj-rollback");
    let fail_bare = git_repos::init_bare_repo(&dir.path, &fail_id, "main")?;
    let collide_wt_id = WorktreeId::new("wt-collide");
    let colliding_path = git_repos::path_to_utf8(&resolve_or_keep(
        dir.path
            .join("worktrees")
            .join(fail_id.as_str())
            .join(collide_wt_id.as_str()),
    ))?;
    let blocker = store.create_worktree(&NewProjectWorktree {
        id: WorktreeId::new("wt-blocker"),
        project_id: created.id.clone(),
        name: String::from("blocker"),
        branch: Some(String::from("blocker")),
        path: colliding_path,
        is_primary: false,
    })?;
    assert!(!blocker.is_primary);

    let fail_input = NewProject {
        id: fail_id.clone(),
        name: String::from("Rollback"),
        root_path: git_repos::path_to_utf8(&fail_bare)?,
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: None,
    };
    let failure = persist_managed_project_with_worktree_id(
        &cleanup,
        &dir.path,
        &fail_input,
        collide_wt_id,
        "main",
    );
    assert!(matches!(
        failure,
        Err(ref err)
            if err.status_code() == StatusCode::CONFLICT
                && err.error_code() == "duplicate_worktree_path"
    ));
    assert_eq!(store.get_project(&fail_id)?, None);
    assert!(store.list_worktrees(&fail_id)?.is_empty());
    assert!(!fail_bare.exists());
    assert!(!dir.path.join("worktrees").join(fail_id.as_str()).exists());
    Ok(())
}
