// SPDX-License-Identifier: AGPL-3.0-only

mod security_tests;

use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;

use axum::http::StatusCode;
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::{SqliteStore, StoreError};
use uuid::Uuid;

use super::{resolve_project_file_path, resolve_worktree_file_path};

#[derive(Debug)]
enum FilesApiTestError {
    Io(io::Error),
    Store(StoreError),
    NonUtf8Path,
}

impl fmt::Display for FilesApiTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::NonUtf8Path => formatter.write_str("test path is not valid UTF-8"),
        }
    }
}

impl Error for FilesApiTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::NonUtf8Path => None,
        }
    }
}

impl From<io::Error> for FilesApiTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for FilesApiTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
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

fn path_str(path: &std::path::Path) -> Result<String, FilesApiTestError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or(FilesApiTestError::NonUtf8Path)
}

#[test]
fn resolve_project_file_path_serves_managed_git_primary_worktree() -> Result<(), FilesApiTestError>
{
    let dir = TempDir::new("beamshift-files-api-managed")?;
    let store = SqliteStore::open(&dir.path)?;

    let bare_dir = dir.path.join("repos").join("proj-managed.git");
    let primary_dir = dir.path.join("worktrees").join("primary");
    let secondary_dir = dir.path.join("worktrees").join("secondary");
    let outside_file = dir.path.join("secret.txt");
    fs::create_dir_all(&bare_dir)?;
    fs::create_dir_all(primary_dir.join("src"))?;
    fs::create_dir_all(secondary_dir.join("src"))?;
    fs::write(&outside_file, "secret")?;
    let primary_file = primary_dir.join("src").join("lib.rs");
    let secondary_only = secondary_dir.join("src").join("feature.rs");
    fs::write(&primary_file, "pub fn primary() {}\n")?;
    fs::write(&secondary_only, "pub fn secondary() {}\n")?;

    let (project, primary) = store.create_project_with_primary_worktree(
        &NewProject {
            id: ProjectId::new("proj-managed"),
            name: String::from("Managed"),
            root_path: path_str(&bare_dir)?,
            source_kind: ProjectSourceKind::ManagedGit,
            remote_url: None,
        },
        &NewProjectWorktree {
            id: WorktreeId::new("wt-primary"),
            project_id: ProjectId::new("proj-managed"),
            name: String::from("main"),
            branch: Some(String::from("main")),
            path: path_str(&primary_dir)?,
            is_primary: true,
        },
    )?;
    assert!(primary.is_primary);

    let secondary = store.create_worktree(&NewProjectWorktree {
        id: WorktreeId::new("wt-secondary"),
        project_id: project.id.clone(),
        name: String::from("feat"),
        branch: Some(String::from("feat")),
        path: path_str(&secondary_dir)?,
        is_primary: false,
    })?;
    assert!(!secondary.is_primary);

    let resolved = resolve_project_file_path(&store, project.id.as_str(), "src/lib.rs");
    assert_eq!(resolved, Ok(fs::canonicalize(&primary_file)?));

    let missing_in_primary =
        resolve_project_file_path(&store, project.id.as_str(), "src/feature.rs");
    assert_eq!(
        missing_in_primary,
        Err((StatusCode::NOT_FOUND, "File not found."))
    );

    let resolved_secondary = resolve_worktree_file_path(
        &store,
        project.id.as_str(),
        secondary.id.as_str(),
        "src/feature.rs",
    );
    assert_eq!(resolved_secondary, Ok(fs::canonicalize(&secondary_only)?));

    let traversal = resolve_project_file_path(&store, project.id.as_str(), "../secret.txt");
    assert_eq!(
        traversal,
        Err((StatusCode::FORBIDDEN, "Invalid file path."))
    );
    Ok(())
}

#[test]
fn resolve_project_file_path_errors_when_managed_git_has_no_primary_worktree()
-> Result<(), FilesApiTestError> {
    let dir = TempDir::new("beamshift-files-api-no-primary")?;
    let store = SqliteStore::open(&dir.path)?;

    let bare_dir = dir.path.join("repos").join("proj-orphan.git");
    let secondary_dir = dir.path.join("worktrees").join("secondary");
    fs::create_dir_all(&bare_dir)?;
    fs::create_dir_all(&secondary_dir)?;
    fs::write(secondary_dir.join("README.md"), "hello\n")?;

    let project = store.create_project(&NewProject {
        id: ProjectId::new("proj-orphan"),
        name: String::from("Orphan"),
        root_path: path_str(&bare_dir)?,
        source_kind: ProjectSourceKind::ManagedGit,
        remote_url: None,
    })?;
    let secondary = store.create_worktree(&NewProjectWorktree {
        id: WorktreeId::new("wt-only-secondary"),
        project_id: project.id.clone(),
        name: String::from("feat"),
        branch: Some(String::from("feat")),
        path: path_str(&secondary_dir)?,
        is_primary: false,
    })?;
    assert!(!secondary.is_primary);

    let res = resolve_project_file_path(&store, project.id.as_str(), "README.md");
    assert_eq!(
        res,
        Err((StatusCode::NOT_FOUND, "Project has no primary worktree."))
    );
    Ok(())
}

#[test]
fn resolve_scratch_file_path_confines_files_and_rejects_escapes_and_project_ids()
-> Result<(), FilesApiTestError> {
    use std::os::unix::fs::symlink;

    use beamshift_core::ledger::LedgerStore;

    let dir = TempDir::new("beamshift-files-api-scratch")?;
    let store = SqliteStore::open(&dir.path)?;

    let project_dir = dir.path.join("proj");
    fs::create_dir_all(&project_dir)?;
    let project = store.create_project(&NewProject {
        id: ProjectId::new("proj-not-scratch"),
        name: String::from("Proj"),
        root_path: path_str(&project_dir)?,
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    let project_conv = store.create_conversation(&project.id)?;

    let scratch_session = crate::scratch::create_scratch_session_with_check(|_| false)
        .map_err(|err| io::Error::other(err.to_string()))?;
    let scratch_dir_guard = TempDir {
        path: scratch_session.dir.clone(),
    };
    let scratch_file = scratch_dir_guard.path.join("out").join("report.html");
    fs::create_dir_all(scratch_dir_guard.path.join("out"))?;
    fs::write(&scratch_file, "<h1>ok</h1>")?;

    let outside_secret = dir.path.join("outside.txt");
    fs::write(&outside_secret, "secret")?;
    symlink(&outside_secret, scratch_dir_guard.path.join("escape.txt"))?;

    let (scratch_conv, _) = store.create_scratch_conversation(
        &scratch_session.name,
        &path_str(&scratch_dir_guard.path)?,
        &[],
    )?;

    let resolved = super::resolve_scratch_file_path(&store, scratch_conv.id, "out/report.html");
    assert_eq!(resolved, Ok(fs::canonicalize(&scratch_file)?));

    let traversal = super::resolve_scratch_file_path(&store, scratch_conv.id, "../outside.txt");
    assert_eq!(
        traversal,
        Err((StatusCode::FORBIDDEN, "Invalid file path."))
    );

    let sym_escape = super::resolve_scratch_file_path(&store, scratch_conv.id, "escape.txt");
    assert_eq!(
        sym_escape,
        Err((
            StatusCode::FORBIDDEN,
            "File is outside the project directory."
        ))
    );

    let wrong_kind = super::resolve_scratch_file_path(&store, project_conv.id, "out/report.html");
    assert_eq!(
        wrong_kind,
        Err((StatusCode::NOT_FOUND, "Scratch conversation not found."))
    );
    Ok(())
}
