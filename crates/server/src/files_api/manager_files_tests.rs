// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use axum::http::StatusCode;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_store::SqliteStore;
use uuid::Uuid;

use crate::manager_vm::workspace_dir_for;

use super::resolve_manager_file_path;

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("failed to clean up temp dir {}: {err}", self.path.display());
        }
    }
}

#[test]
fn resolve_manager_file_path_confines_workspace_and_validates_conversation()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-manager-files-unit")?;
    let store = SqliteStore::open(&dir.path)?;

    let project_a = ProjectId::new("proj-a");
    let project_b = ProjectId::new("proj-b");
    for (pid, name) in [(&project_a, "Alpha"), (&project_b, "Beta")] {
        let root = dir.path.join(name);
        fs::create_dir_all(&root)?;
        drop(store.create_project(&NewProject {
            id: pid.clone(),
            name: name.to_owned(),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?);
    }

    let mgr_a = store.create_conversation(&project_a)?;
    let mgr_b = store.create_conversation(&project_b)?;
    let coding_a =
        store.create_conversation_for_kind(&project_a, ConversationKind::Coding, None)?;
    let scratch_dir = dir.path.join("scratch-dir");
    fs::create_dir_all(&scratch_dir)?;
    let (scratch_conv, _) =
        store.create_scratch_conversation("scratch-unit", &scratch_dir.to_string_lossy(), &[])?;

    let ws_a = workspace_dir_for(&dir.path, mgr_a.id);
    let ws_b = workspace_dir_for(&dir.path, mgr_b.id);
    fs::create_dir_all(ws_a.join("nested/sub"))?;
    fs::create_dir_all(&ws_b)?;

    let root_file = ws_a.join("notes.md");
    let nested_file = ws_a.join("nested/sub/report.html");
    let other_conv_file = ws_b.join("other.txt");
    let outside_secret = dir.path.join("outside.txt");
    fs::write(&root_file, "# Notes\n")?;
    fs::write(&nested_file, "<h1>Report</h1>")?;
    fs::write(&other_conv_file, "other-conv")?;
    fs::write(&outside_secret, "secret")?;
    symlink(&outside_secret, ws_a.join("escape-outside.txt"))?;
    symlink(&other_conv_file, ws_a.join("escape-sibling.txt"))?;

    assert_eq!(
        resolve_manager_file_path(&store, &ws_a, &project_a, mgr_a.id, "notes.md"),
        Ok(fs::canonicalize(&root_file)?)
    );
    assert_eq!(
        resolve_manager_file_path(
            &store,
            &ws_a,
            &project_a,
            mgr_a.id,
            "nested/sub/report.html"
        ),
        Ok(fs::canonicalize(&nested_file)?)
    );
    assert_eq!(
        resolve_manager_file_path(&store, &ws_a, &project_a, mgr_a.id, "missing.txt"),
        Err((StatusCode::NOT_FOUND, "File not found."))
    );
    assert_eq!(
        resolve_manager_file_path(&store, &ws_a, &project_a, mgr_a.id, "nested"),
        Err((StatusCode::BAD_REQUEST, "Path is not a regular file."))
    );
    assert_eq!(
        resolve_manager_file_path(&store, &ws_a, &project_a, mgr_a.id, "../outside.txt"),
        Err((StatusCode::FORBIDDEN, "Invalid file path."))
    );
    assert_eq!(
        resolve_manager_file_path(&store, &ws_a, &project_a, mgr_a.id, "escape-outside.txt"),
        Err((
            StatusCode::FORBIDDEN,
            "File is outside the project directory."
        ))
    );
    assert_eq!(
        resolve_manager_file_path(&store, &ws_a, &project_a, mgr_a.id, "escape-sibling.txt"),
        Err((
            StatusCode::FORBIDDEN,
            "File is outside the project directory."
        ))
    );
    assert_eq!(
        resolve_manager_file_path(&store, &ws_a, &project_b, mgr_a.id, "notes.md"),
        Err((StatusCode::NOT_FOUND, "Manager conversation not found."))
    );
    assert_eq!(
        resolve_manager_file_path(&store, &ws_a, &project_a, coding_a.id, "notes.md"),
        Err((StatusCode::NOT_FOUND, "Manager conversation not found."))
    );
    assert_eq!(
        resolve_manager_file_path(&store, &ws_a, &project_a, scratch_conv.id, "notes.md"),
        Err((StatusCode::NOT_FOUND, "Manager conversation not found."))
    );
    assert_eq!(
        resolve_manager_file_path(
            &store,
            &ws_a,
            &project_a,
            ConversationId::new(999_999),
            "notes.md"
        ),
        Err((StatusCode::NOT_FOUND, "Manager conversation not found."))
    );

    Ok(())
}
