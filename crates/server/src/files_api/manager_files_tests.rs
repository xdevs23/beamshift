// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::io::Read;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_store::SqliteStore;
use uuid::Uuid;

use crate::manager_vm::workspace_dir_for;

use super::open_manager_file;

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
fn open_manager_file_confines_workspace_rejects_symlinks_and_validates_conversation()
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
    fs::create_dir_all(ws_a.join("attachments"))?;
    fs::create_dir_all(&ws_b)?;

    let root_file = ws_a.join("notes.md");
    let nested_file = ws_a.join("nested/sub/report.html");
    let attachment_png = ws_a.join("attachments/shot.png");
    let other_conv_file = ws_b.join("other.txt");
    let outside_secret = dir.path.join("outside.txt");
    fs::write(&root_file, "# Notes\n")?;
    fs::write(&nested_file, "<h1>Report</h1>")?;
    fs::write(&attachment_png, b"\x89PNG\r\n\x1a\npng-data")?;
    fs::write(&other_conv_file, "other-conv")?;
    fs::write(&outside_secret, "secret")?;
    symlink(&outside_secret, ws_a.join("escape-outside.txt"))?;
    symlink(&other_conv_file, ws_a.join("escape-sibling.txt"))?;
    symlink(&root_file, ws_a.join("inside-symlink.md"))?;
    symlink(ws_a.join("nested"), ws_a.join("inside-dir-link"))?;

    assert_opened_reads(&store, &ws_a, &project_a, mgr_a.id)?;
    assert_rejected_opens(
        &store,
        &ws_a,
        &project_a,
        &project_b,
        mgr_a.id,
        coding_a.id,
        scratch_conv.id,
    );
    Ok(())
}

fn assert_opened_reads(
    store: &SqliteStore,
    ws_a: &Path,
    project_a: &ProjectId,
    mgr_a_id: ConversationId,
) -> Result<(), Box<dyn Error>> {
    let mut opened_root =
        open_manager_file(store, ws_a, project_a, mgr_a_id, "notes.md").map_err(|(_, msg)| msg)?;
    assert_eq!(opened_root.display_path, Path::new("notes.md"));
    assert_eq!(opened_root.sniffed_attachment_media_type, None);
    let mut root_contents = String::new();
    let root_len = opened_root.file.read_to_string(&mut root_contents)?;
    assert!(root_len > 0);
    assert_eq!(root_contents, "# Notes\n");

    let mut opened_nested =
        open_manager_file(store, ws_a, project_a, mgr_a_id, "nested/sub/report.html")
            .map_err(|(_, msg)| msg)?;
    assert_eq!(
        opened_nested.display_path,
        Path::new("nested/sub/report.html")
    );
    assert_eq!(opened_nested.sniffed_attachment_media_type, None);
    let mut nested_contents = String::new();
    let nested_len = opened_nested.file.read_to_string(&mut nested_contents)?;
    assert!(nested_len > 0);
    assert_eq!(nested_contents, "<h1>Report</h1>");

    let mut opened_attachment =
        open_manager_file(store, ws_a, project_a, mgr_a_id, "attachments/shot.png")
            .map_err(|(_, msg)| msg)?;
    assert_eq!(
        opened_attachment.sniffed_attachment_media_type,
        Some("image/png")
    );
    let mut att_bytes = Vec::new();
    let att_len = opened_attachment.file.read_to_end(&mut att_bytes)?;
    assert!(att_len > 0);
    assert_eq!(att_bytes, b"\x89PNG\r\n\x1a\npng-data");
    Ok(())
}

fn assert_rejected_opens(
    store: &SqliteStore,
    ws_a: &Path,
    project_a: &ProjectId,
    project_b: &ProjectId,
    mgr_a_id: ConversationId,
    coding_a_id: ConversationId,
    scratch_id: ConversationId,
) {
    assert_eq!(
        open_manager_file(store, ws_a, project_a, mgr_a_id, "missing.txt").err(),
        Some((StatusCode::NOT_FOUND, "File not found."))
    );
    assert_eq!(
        open_manager_file(store, ws_a, project_a, mgr_a_id, "nested").err(),
        Some((StatusCode::BAD_REQUEST, "Path is not a regular file."))
    );
    assert_eq!(
        open_manager_file(store, ws_a, project_a, mgr_a_id, "../outside.txt").err(),
        Some((StatusCode::FORBIDDEN, "Invalid file path."))
    );
    for symlink_rel in [
        "escape-outside.txt",
        "escape-sibling.txt",
        "inside-symlink.md",
        "inside-dir-link/sub/report.html",
    ] {
        assert_eq!(
            open_manager_file(store, ws_a, project_a, mgr_a_id, symlink_rel).err(),
            Some((
                StatusCode::FORBIDDEN,
                "Symbolic links are not permitted in workspace files."
            )),
            "expected symlink rejection for {symlink_rel}"
        );
    }
    for (project, cid) in [
        (project_b, mgr_a_id),
        (project_a, coding_a_id),
        (project_a, scratch_id),
        (project_a, ConversationId::new(999_999)),
    ] {
        assert_eq!(
            open_manager_file(store, ws_a, project, cid, "notes.md").err(),
            Some((StatusCode::NOT_FOUND, "Manager conversation not found."))
        );
    }
}
