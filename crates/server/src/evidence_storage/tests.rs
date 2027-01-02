// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::io::Read;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use beamshift_core::board_evidence::TaskEvidenceId;
use beamshift_core::project::ProjectId;
use uuid::Uuid;

use super::{
    EvidenceRoot, OpenEvidenceContentError, StageEvidenceError, open_evidence_content,
    read_evidence_metadata, remove_project_evidence_dir, stage_evidence_from_confined_roots,
};

mod source_tests;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ignored = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn stages_commits_and_opens_safe_raster_image_and_spoofed_png() -> Result<(), Box<dyn Error>> {
    let temp = TempDir::new("beamshift-evidence-store-img")?;
    let data_dir = temp.path.join("data");
    let workspace = temp.path.join("workspace");
    fs::create_dir_all(&data_dir)?;
    fs::create_dir_all(workspace.join("shots"))?;

    let png_bytes = b"\x89PNG\r\n\x1a\npng-payload";
    fs::write(workspace.join("shots/ui.png"), png_bytes)?;
    fs::write(
        workspace.join("shots/spoofed.png"),
        b"<script>alert(1)</script>",
    )?;

    let project_id = ProjectId::new("proj-ev-img");
    let roots = vec![EvidenceRoot::new(workspace.clone())];

    let staged =
        stage_evidence_from_confined_roots(&data_dir, &project_id, "shots/ui.png", &roots)?;
    let eid = TaskEvidenceId::new(11);
    let committed = staged.commit(eid)?;
    assert_eq!(committed.filename, "ui.png");
    assert_eq!(committed.mime_type, "image/png");
    assert!(committed.is_image);
    assert_eq!(committed.size_bytes, u64::try_from(png_bytes.len())?);

    let read_meta = read_evidence_metadata(&data_dir, &project_id, eid)
        .ok_or("expected committed evidence metadata")?;
    assert_eq!(read_meta, committed);

    let mut opened = open_evidence_content(&data_dir, &project_id, eid)?;
    assert_eq!(opened.sniffed_mime_type, "image/png");
    let mut loaded = Vec::new();
    let read_len = opened.file.read_to_end(&mut loaded)?;
    assert_eq!(read_len, png_bytes.len());
    assert_eq!(loaded, png_bytes);

    let spoofed_staged =
        stage_evidence_from_confined_roots(&data_dir, &project_id, "shots/spoofed.png", &roots)?;
    let spoofed_eid = TaskEvidenceId::new(12);
    let spoofed_meta = spoofed_staged.commit(spoofed_eid)?;
    assert_eq!(spoofed_meta.mime_type, "text/html");
    assert!(!spoofed_meta.is_image);

    let opened_spoofed = open_evidence_content(&data_dir, &project_id, spoofed_eid)?;
    assert_eq!(opened_spoofed.sniffed_mime_type, "text/html");

    Ok(())
}

#[test]
fn rejects_symlinks_traversal_outside_root_and_directories() -> Result<(), Box<dyn Error>> {
    let temp = TempDir::new("beamshift-evidence-store-sec")?;
    let data_dir = temp.path.join("data");
    let workspace = temp.path.join("workspace");
    let outside = temp.path.join("outside");
    fs::create_dir_all(&data_dir)?;
    fs::create_dir_all(workspace.join("subdir"))?;
    fs::create_dir_all(&outside)?;

    let secret = outside.join("secret.txt");
    fs::write(&secret, b"top-secret")?;
    fs::write(workspace.join("real.txt"), b"ok")?;
    symlink(&secret, workspace.join("escape-link.txt"))?;
    symlink(workspace.join("real.txt"), workspace.join("local-link.txt"))?;

    let project_id = ProjectId::new("proj-ev-sec");
    let roots = vec![EvidenceRoot::new(workspace.clone())];

    assert!(matches!(
        stage_evidence_from_confined_roots(&data_dir, &project_id, "../outside/secret.txt", &roots),
        Err(StageEvidenceError::InvalidPath)
    ));
    assert!(matches!(
        stage_evidence_from_confined_roots(
            &data_dir,
            &project_id,
            "subdir/../../outside/secret.txt",
            &roots
        ),
        Err(StageEvidenceError::InvalidPath)
    ));
    assert!(matches!(
        stage_evidence_from_confined_roots(&data_dir, &project_id, "subdir\\file.txt", &roots),
        Err(StageEvidenceError::InvalidPath)
    ));
    assert!(matches!(
        stage_evidence_from_confined_roots(&data_dir, &project_id, "escape-link.txt", &roots),
        Err(StageEvidenceError::Symlink)
    ));
    assert!(matches!(
        stage_evidence_from_confined_roots(&data_dir, &project_id, "local-link.txt", &roots),
        Err(StageEvidenceError::Symlink)
    ));
    assert!(matches!(
        stage_evidence_from_confined_roots(
            &data_dir,
            &project_id,
            &secret.to_string_lossy(),
            &roots,
        ),
        Err(StageEvidenceError::OutsideRoot)
    ));
    assert!(matches!(
        stage_evidence_from_confined_roots(&data_dir, &project_id, "subdir", &roots),
        Err(StageEvidenceError::NotRegular)
    ));
    assert!(matches!(
        stage_evidence_from_confined_roots(
            &data_dir,
            &project_id,
            "https://example.com/a.png",
            &roots
        ),
        Err(StageEvidenceError::NotLocalPath)
    ));
    assert!(matches!(
        stage_evidence_from_confined_roots(&data_dir, &project_id, "missing.log", &roots),
        Err(StageEvidenceError::NotFound)
    ));

    let abs_uri = format!("file://{}", workspace.join("real.txt").to_string_lossy());
    let staged_uri = stage_evidence_from_confined_roots(&data_dir, &project_id, &abs_uri, &roots)?;
    let eid = TaskEvidenceId::new(21);
    let committed = staged_uri.commit(eid)?;
    assert_eq!(committed.filename, "real.txt");
    assert_eq!(committed.mime_type, "text/plain");

    let payload_path = data_dir
        .join("board-evidence")
        .join(project_id.as_str())
        .join("21")
        .join("payload");
    fs::remove_file(&payload_path)?;
    symlink(&secret, &payload_path)?;
    assert!(matches!(
        open_evidence_content(&data_dir, &project_id, eid),
        Err(OpenEvidenceContentError::Symlink)
    ));

    remove_project_evidence_dir(&data_dir, &project_id);
    assert!(
        !data_dir
            .join("board-evidence")
            .join(project_id.as_str())
            .exists()
    );
    Ok(())
}

#[test]
fn sniffs_text_diff_markdown_json_html_svg_and_pdf() -> Result<(), Box<dyn Error>> {
    let temp = TempDir::new("beamshift-evidence-store-types")?;
    let data_dir = temp.path.join("data");
    let workspace = temp.path.join("workspace");
    fs::create_dir_all(&data_dir)?;
    fs::create_dir_all(&workspace)?;

    let samples: [(&str, &[u8], &str); 6] = [
        ("changes.diff", b"--- a/foo\n+++ b/foo\n", "text/plain"),
        (
            "notes.md",
            b"# Report\nAll checks passed.\n",
            "text/markdown",
        ),
        ("result.json", b"{\"ok\":true}\n", "application/json"),
        (
            "report.html",
            b"<!doctype html><html><body>ok</body></html>",
            "text/html",
        ),
        (
            "chart.svg",
            b"\x3csvg xmlns=\"http://www.w3.org/2000/svg\"\x3e\x3c/svg\x3e",
            "image/svg+xml",
        ),
        ("doc.pdf", b"%PDF-1.7\n1 0 obj\n", "application/pdf"),
    ];

    let project_id = ProjectId::new("proj-ev-types");
    let roots = vec![EvidenceRoot::new(workspace.clone())];
    for (idx, (name, bytes, expected_mime)) in samples.into_iter().enumerate() {
        fs::write(workspace.join(name), bytes)?;
        let staged = stage_evidence_from_confined_roots(&data_dir, &project_id, name, &roots)?;
        let eid = TaskEvidenceId::new(i64::try_from(idx + 1)?);
        let committed = staged.commit(eid)?;
        assert_eq!(committed.mime_type, expected_mime, "file={name}");
        assert!(
            !committed.is_image,
            "file={name} should not be raster image"
        );
    }

    Ok(())
}
