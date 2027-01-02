// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use beamshift_core::board_evidence::TaskEvidenceId;
use beamshift_core::project::ProjectId;

use super::super::{
    EvidenceRoot, StageEvidenceError, open_evidence_content, stage_evidence_from_confined_roots,
};
use super::TempDir;

struct SourceFixture {
    temp: TempDir,
    data_dir: PathBuf,
    workspace: PathBuf,
    project_id: ProjectId,
}

impl SourceFixture {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let temp = TempDir::new(prefix)?;
        let data_dir = temp.path.join("data");
        let workspace = temp.path.join("workspace");
        fs::create_dir_all(&data_dir)?;
        fs::create_dir_all(workspace.join("sub/out"))?;
        fs::write(workspace.join("sub/out/report.html"), "<html>sub</html>")?;
        fs::write(workspace.join("outside.txt"), "outside")?;
        Ok(Self {
            temp,
            data_dir,
            workspace,
            project_id: ProjectId::new("proj-ev-source"),
        })
    }

    fn confined_root(&self) -> EvidenceRoot {
        EvidenceRoot::new(self.workspace.clone())
            .confined_to("sub")
            .mounted_at("/project")
    }

    fn staged_filename(
        &self,
        reference: &str,
        root: EvidenceRoot,
    ) -> Result<(String, String), Box<dyn Error>> {
        let eid = TaskEvidenceId::new(1);
        let meta = stage_evidence_from_confined_roots(
            &self.data_dir,
            &self.project_id,
            reference,
            &[root],
        )?
        .commit(eid)?;
        let opened = open_evidence_content(&self.data_dir, &self.project_id, eid)?;
        Ok((meta.filename, std::io::read_to_string(opened.file)?))
    }

    fn rejection(&self, reference: &str) -> Option<StageEvidenceError> {
        stage_evidence_from_confined_roots(
            &self.data_dir,
            &self.project_id,
            reference,
            &[self.confined_root()],
        )
        .err()
    }
}

fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn symlink_replacing_confined_subdir_is_never_followed() -> Result<(), Box<dyn Error>> {
    let fx = SourceFixture::new("beamshift-evidence-subdir-swap")?;
    let secrets = fx.temp.path.join("secrets");
    fs::create_dir_all(secrets.join("out"))?;
    fs::write(secrets.join("out/report.html"), "stolen")?;
    fs::rename(fx.workspace.join("sub"), fx.workspace.join("moved"))?;
    symlink(&secrets, fx.workspace.join("sub"))?;

    for reference in [
        String::from("out/report.html"),
        String::from("/project/out/report.html"),
        display(&fx.workspace.join("sub/out/report.html")),
        display(&secrets.join("out/report.html")),
    ] {
        assert!(
            matches!(fx.rejection(&reference), Some(StageEvidenceError::Symlink)),
            "{reference}"
        );
    }
    assert!(!fx.data_dir.join("board-evidence").exists());
    Ok(())
}

#[test]
fn symlinked_parent_directory_inside_confined_root_is_rejected() -> Result<(), Box<dyn Error>> {
    let fx = SourceFixture::new("beamshift-evidence-parent-link")?;
    symlink(&fx.workspace, fx.workspace.join("sub/up"))?;
    for reference in [
        String::from("up/outside.txt"),
        display(&fx.workspace.join("sub/up/outside.txt")),
    ] {
        assert!(
            matches!(fx.rejection(&reference), Some(StageEvidenceError::Symlink)),
            "{reference}"
        );
    }
    assert!(matches!(
        fx.rejection(&display(&fx.workspace.join("outside.txt"))),
        Some(StageEvidenceError::OutsideRoot)
    ));
    Ok(())
}

#[test]
fn relative_absolute_and_mounted_references_open_the_same_confined_file()
-> Result<(), Box<dyn Error>> {
    let fx = SourceFixture::new("beamshift-evidence-same-file")?;
    let absolute = display(&fx.workspace.join("sub/out/report.html"));
    for reference in [
        String::from("out/report.html"),
        absolute.clone(),
        format!("file://{absolute}"),
        String::from("/project/out/report.html"),
        String::from("file:///project/out/report.html"),
        String::from("file:///project/out/report%2Ehtml#top"),
    ] {
        assert_eq!(
            fx.staged_filename(&reference, fx.confined_root())?,
            (
                String::from("report.html"),
                String::from("<html>sub</html>")
            ),
            "{reference}"
        );
    }
    Ok(())
}

#[test]
fn location_suffix_is_stripped_only_when_the_literal_file_is_missing() -> Result<(), Box<dyn Error>>
{
    let fx = SourceFixture::new("beamshift-evidence-location")?;
    fs::write(fx.workspace.join("sub/lib.rs"), "base")?;
    for reference in [
        "lib.rs#L12",
        "lib.rs:42",
        "lib.rs:42:10",
        "/project/lib.rs:42",
        "file:///project/lib.rs:42:10",
    ] {
        assert_eq!(
            fx.staged_filename(reference, fx.confined_root())?,
            (String::from("lib.rs"), String::from("base")),
            "{reference}"
        );
    }

    fs::write(fx.workspace.join("sub/lib.rs:42"), "literal")?;
    assert_eq!(
        fx.staged_filename("lib.rs:42", fx.confined_root())?.1,
        "literal"
    );
    assert!(matches!(
        fx.rejection("missing.rs:42"),
        Some(StageEvidenceError::NotFound)
    ));
    Ok(())
}
