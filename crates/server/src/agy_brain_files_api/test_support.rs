// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use beamshift_contracts::HarnessId;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_harness::{
    HarnessManifest, TerminalSessionDiscoveryEnv, agentic_vm_project_state_dir,
};
use beamshift_store::SqliteStore;
use uuid::Uuid;

use super::resolve::{AgyBrainOpenRequest, OpenedAgyBrainFile, open_agy_brain_file};
use crate::harness_policy::HarnessPolicy;
use crate::scratch;

pub(super) const SAMPLE_AGY_CONV_ID: &str = "00000000-0000-4000-8000-000000000001";
pub(super) const OTHER_AGY_CONV_ID: &str = "00000000-0000-4000-8000-000000000002";
pub(super) const SAMPLE_SHOT_REL: &str = "scratch/capture/04-preview.png";
pub(super) const SAMPLE_PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";

pub(super) struct TempDir {
    pub(super) path: PathBuf,
}

impl TempDir {
    pub(super) fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    pub(super) fn from_existing(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if self.path.exists()
            && let Err(err) = fs::remove_dir_all(&self.path)
        {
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

pub(super) fn read_opened_bytes(
    opened: Result<OpenedAgyBrainFile, (StatusCode, &'static str)>,
) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut opened =
        opened.map_err(|(status, msg)| format!("unexpected AGY brain error {status}: {msg}"))?;
    let mut bytes = Vec::new();
    let read_len = opened.file.read_to_end(&mut bytes)?;
    assert_eq!(u64::try_from(read_len)?, opened.metadata.len());
    Ok(bytes)
}

pub(super) fn create_test_harness_policy() -> Result<HarnessPolicy, Box<dyn Error>> {
    let manifest = HarnessManifest::from_nonfree_flags(BTreeMap::new(), BTreeMap::new());
    let layer = beamshift_harnesses::load_harness_layer(manifest)?;
    Ok(HarnessPolicy::new(Arc::new(layer)))
}

pub(super) fn agy_harness_id() -> Result<HarnessId, Box<dyn Error>> {
    Ok(HarnessId::parse("agy")?)
}

pub(super) struct ResolverFixture {
    pub(super) dir: TempDir,
    pub(super) store: SqliteStore,
    pub(super) harnesses: HarnessPolicy,
    pub(super) home_dir: PathBuf,
    pub(super) state_home: PathBuf,
    pub(super) data_dir: PathBuf,
    pub(super) project_id: ProjectId,
    pub(super) project_dir: PathBuf,
    pub(super) wt_dir: PathBuf,
    pub(super) scratch_dir_guard: TempDir,
    pub(super) pm_conv_id: ConversationId,
    pub(super) coding_root_conv_id: ConversationId,
    pub(super) coding_wt_conv_id: ConversationId,
    pub(super) scratch_conv_id: ConversationId,
}

impl ResolverFixture {
    pub(super) fn new() -> Result<Self, Box<dyn Error>> {
        let dir = TempDir::new("beamshift-agy-brain-resolver")?;
        let store = SqliteStore::open(&dir.path.join("db"))?;
        let harnesses = create_test_harness_policy()?;
        let home_dir = dir.path.join("home");
        let state_home = dir.path.join("xdg-state");
        let data_dir = dir.path.join("data");
        let project_dir = dir.path.join("proj-alpha");
        let wt_dir = dir.path.join("wt-feature");
        fs::create_dir_all(&home_dir)?;
        fs::create_dir_all(&state_home)?;
        fs::create_dir_all(&project_dir)?;
        fs::create_dir_all(&wt_dir)?;

        let scratch_session = scratch::create_scratch_session_with_check(|_| false)?;
        let scratch_dir_guard = TempDir::from_existing(scratch_session.dir.clone());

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
        let (scratch_conv, _) = store.create_scratch_conversation(
            &scratch_session.name,
            &path_str(&scratch_dir_guard.path)?,
            &[],
        )?;

        Ok(Self {
            dir,
            store,
            harnesses,
            home_dir,
            state_home,
            data_dir,
            project_id,
            project_dir,
            wt_dir,
            scratch_dir_guard,
            pm_conv_id: pm_conv.id,
            coding_root_conv_id: coding_root_conv.id,
            coding_wt_conv_id: coding_wt_conv.id,
            scratch_conv_id: scratch_conv.id,
        })
    }

    pub(super) fn bind_agy_session(
        &self,
        conv_id: ConversationId,
        agy_conv_id: &str,
    ) -> Result<(), Box<dyn Error>> {
        let agy = agy_harness_id()?;
        let sid = HarnessSessionId::new(agy_conv_id);
        let saved = self
            .store
            .upsert_manager_session(conv_id, &agy, Some(&sid), None)?;
        assert_eq!(saved.conversation_id, conv_id);
        Ok(())
    }

    pub(super) fn seed_state_file(
        &self,
        workdir: &Path,
        agy_conv_id: &str,
        rel: &str,
        bytes: &[u8],
    ) -> Result<PathBuf, Box<dyn Error>> {
        let target = agentic_vm_project_state_dir(&self.state_home, "agy", workdir)
            .ok_or("state dir")?
            .join("brain")
            .join(agy_conv_id)
            .join(rel);
        write_file_with_parents(&target, bytes)?;
        Ok(target)
    }

    pub(super) fn discovery_env(&self) -> TerminalSessionDiscoveryEnv {
        TerminalSessionDiscoveryEnv::isolated(
            Some(self.home_dir.clone()),
            Some(self.state_home.clone()),
            BTreeMap::new(),
        )
    }

    pub(super) fn open_file(
        &self,
        expected_project_id: Option<&ProjectId>,
        conv_id: ConversationId,
        expected_kind: ConversationKind,
        agy_conv_id: &str,
        rel_path: &str,
    ) -> Result<OpenedAgyBrainFile, (StatusCode, &'static str)> {
        let sessions_root = self.data_dir.join("sessions");
        let workspaces_root = self.data_dir.join("manager-workspaces");
        let env = self.discovery_env();
        open_agy_brain_file(
            &self.store,
            &self.harnesses,
            &AgyBrainOpenRequest {
                sessions_root: &sessions_root,
                workspaces_root: &workspaces_root,
                discovery_env: &env,
                expected_project_id,
                conv_id,
                expected_kind,
                agy_conv_id,
                rel_path,
            },
        )
    }
}
