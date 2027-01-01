// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_harness::agentic_vm_project_state_dir;
use beamshift_store::SqliteStore;
use uuid::Uuid;

use super::{AgyBrainResolveRequest, resolve_agy_brain_file_path};

#[path = "agy_brain_files_http_tests.rs"]
mod http_tests;

pub(super) const SAMPLE_AGY_CONV_ID: &str = "297d9df3-8fb4-4fc5-8fc0-d3e8a3af3f59";
pub(super) const SAMPLE_PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
const SAMPLE_SHOT_REL: &str = "scratch/live4/04-garage-crafts.png";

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
        if let Err(err) = fs::remove_dir_all(&self.path) {
            eprintln!("failed to clean up temp dir {}: {err}", self.path.display());
        }
    }
}

pub(super) fn path_str(path: &Path) -> Result<String, Box<dyn Error>> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| "non-UTF-8 test path".into())
}

pub(super) fn write_file_with_parents(path: &Path, bytes: &[u8]) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)?;
    Ok(())
}

struct ResolverFixture {
    dir: TempDir,
    store: SqliteStore,
    state_home: PathBuf,
    data_dir: PathBuf,
    project_id: ProjectId,
    project_dir: PathBuf,
    wt_dir: PathBuf,
    scratch_dir: PathBuf,
    pm_conv_id: ConversationId,
    coding_root_conv_id: ConversationId,
    coding_wt_conv_id: ConversationId,
    scratch_conv_id: ConversationId,
}

impl ResolverFixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = TempDir::new("beamshift-agy-brain-resolver")?;
        let store = SqliteStore::open(&dir.path.join("db"))?;
        let state_home = dir.path.join("xdg-state");
        let data_dir = dir.path.join("data");
        let project_dir = dir.path.join("proj-alpha");
        let wt_dir = dir.path.join("wt-feature");
        let scratch_dir = dir.path.join("scratch-lab");
        fs::create_dir_all(&project_dir)?;
        fs::create_dir_all(&wt_dir)?;
        fs::create_dir_all(&scratch_dir)?;

        let project_id = ProjectId::new("proj-alpha");
        let created = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Alpha"),
            root_path: path_str(&project_dir)?,
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        let worktree = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-feat"),
            project_id: project_id.clone(),
            name: String::from("feat"),
            branch: Some(String::from("feat")),
            path: path_str(&wt_dir)?,
            is_primary: false,
        })?;

        let pm_conv = store.create_conversation(&project_id)?;
        let coding_root_conv =
            store.create_conversation_for_kind(&project_id, ConversationKind::Coding, None)?;
        let coding_wt_conv = store.create_conversation_for_kind(
            &project_id,
            ConversationKind::Coding,
            Some(&worktree.id),
        )?;
        let (scratch_conv, _) =
            store.create_scratch_conversation("lab", &path_str(&scratch_dir)?, &[])?;

        Ok(Self {
            dir,
            store,
            state_home,
            data_dir,
            project_id,
            project_dir,
            wt_dir,
            scratch_dir,
            pm_conv_id: pm_conv.id,
            coding_root_conv_id: coding_root_conv.id,
            coding_wt_conv_id: coding_wt_conv.id,
            scratch_conv_id: scratch_conv.id,
        })
    }

    fn seed_state_file(&self, workdir: &Path, rel: &str) -> Result<PathBuf, Box<dyn Error>> {
        let target = agentic_vm_project_state_dir(&self.state_home, "agy", workdir)
            .ok_or("state dir")?
            .join("brain")
            .join(SAMPLE_AGY_CONV_ID)
            .join(rel);
        write_file_with_parents(&target, SAMPLE_PNG_BYTES)?;
        Ok(target)
    }

    fn resolve(
        &self,
        expected_project_id: Option<&ProjectId>,
        conv_id: ConversationId,
        expected_kind: ConversationKind,
        rel_path: &str,
    ) -> Result<PathBuf, (StatusCode, &'static str)> {
        let session_dir = self
            .data_dir
            .join(format!("sessions/conv-{}", conv_id.as_i64()));
        let workspace_dir = self
            .data_dir
            .join(format!("manager-workspaces/conv-{}", conv_id.as_i64()));
        resolve_agy_brain_file_path(
            &self.store,
            &AgyBrainResolveRequest {
                session_dir: &session_dir,
                workspace_dir: &workspace_dir,
                state_home: Some(&self.state_home),
                expected_project_id,
                conv_id,
                expected_kind,
                agy_conv_id: SAMPLE_AGY_CONV_ID,
                rel_path,
            },
        )
    }
}

#[test]
fn resolves_state_home_and_fork_priority_across_manager_coding_and_scratch()
-> Result<(), Box<dyn Error>> {
    let fx = ResolverFixture::new()?;
    let pm_workspace = fx.data_dir.join(format!(
        "manager-workspaces/conv-{}",
        fx.pm_conv_id.as_i64()
    ));
    fs::create_dir_all(&pm_workspace)?;

    let pm_png = fx.seed_state_file(&pm_workspace, SAMPLE_SHOT_REL)?;
    let coding_root_png = fx.seed_state_file(&fx.project_dir, SAMPLE_SHOT_REL)?;
    let coding_wt_png = fx.seed_state_file(&fx.wt_dir, "scratch/live4/wt-shot.png")?;
    let scratch_png = fx.seed_state_file(&fx.scratch_dir, "scratch/live4/scratch-shot.png")?;

    let p = Some(&fx.project_id);
    assert_eq!(
        fx.resolve(p, fx.pm_conv_id, ConversationKind::Manager, SAMPLE_SHOT_REL),
        Ok(fs::canonicalize(&pm_png)?)
    );
    assert_eq!(
        fx.resolve(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            SAMPLE_SHOT_REL
        ),
        Ok(fs::canonicalize(&coding_root_png)?)
    );
    assert_eq!(
        fx.resolve(
            p,
            fx.coding_wt_conv_id,
            ConversationKind::Coding,
            "scratch/live4/wt-shot.png"
        ),
        Ok(fs::canonicalize(&coding_wt_png)?)
    );
    assert_eq!(
        fx.resolve(
            p,
            fx.coding_wt_conv_id,
            ConversationKind::Coding,
            SAMPLE_SHOT_REL
        ),
        Err((StatusCode::NOT_FOUND, "File not found."))
    );
    assert_eq!(
        fx.resolve(
            None,
            fx.scratch_conv_id,
            ConversationKind::Scratch,
            "scratch/live4/scratch-shot.png"
        ),
        Ok(fs::canonicalize(&scratch_png)?)
    );

    let brain_root = fx
        .data_dir
        .join(format!("sessions/conv-{}", fx.coding_root_conv_id.as_i64()))
        .join("agy-state/brain")
        .join(SAMPLE_AGY_CONV_ID);
    let fork_png = brain_root.join(SAMPLE_SHOT_REL);
    write_file_with_parents(&fork_png, SAMPLE_PNG_BYTES)?;
    assert_eq!(
        fx.resolve(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            SAMPLE_SHOT_REL
        ),
        Ok(fs::canonicalize(&fork_png)?)
    );

    let internal_log = brain_root.join(".system_generated/logs/transcript.jsonl");
    write_file_with_parents(&internal_log, b"{\"secret\":true}\n")?;
    symlink(&internal_log, brain_root.join("sneaky.png"))?;
    assert_eq!(
        fx.resolve(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            "sneaky.png"
        ),
        Err((StatusCode::NOT_FOUND, "File not found."))
    );

    let outside_secret = fx.dir.path.join("outside.png");
    fs::write(&outside_secret, b"outside")?;
    symlink(&outside_secret, brain_root.join("escape.png"))?;
    assert_eq!(
        fx.resolve(
            p,
            fx.coding_root_conv_id,
            ConversationKind::Coding,
            "escape.png"
        ),
        Err((
            StatusCode::FORBIDDEN,
            "File is outside the project directory."
        ))
    );
    Ok(())
}
