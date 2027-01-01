// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use beamshift_contracts::HarnessId;
use beamshift_core::imported_terminal_session::{
    ImportTerminalSessionTx, ImportedTerminalSessionStore, TerminalSessionImportMode,
};
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::manager_session::HarnessSessionId;
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_harness::{HarnessManifest, ImportedSessionVmMount, TerminalSessionDiscoveryEnv};
use beamshift_store::SqliteStore;
use uuid::Uuid;

use super::{
    canonicalize_existing_ancestor, resolve_imported_session_mount,
    resolve_manager_imported_session_mount,
};
use crate::harness_policy::HarnessPolicy;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.0) {
            eprintln!("cleanup failed for {}: {err}", self.0.display());
        }
    }
}

fn claude_project_slug(path: &Path) -> String {
    path.to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn build_harnesses() -> Result<HarnessPolicy, Box<dyn std::error::Error>> {
    let manifest = HarnessManifest::from_nonfree_flags(BTreeMap::new(), BTreeMap::new());
    Ok(HarnessPolicy::new(Arc::new(
        beamshift_harnesses::load_harness_layer(manifest)?,
    )))
}

fn seed_claude_source(
    home_dir: &Path,
    project_path: &Path,
    session_id: &str,
) -> Result<PathBuf, std::io::Error> {
    let cc_source = home_dir
        .join(".claude/projects")
        .join(claude_project_slug(project_path));
    fs::create_dir_all(&cc_source)?;
    fs::write(cc_source.join(format!("{session_id}.jsonl")), "{}\n")?;
    Ok(cc_source)
}

fn create_local_project(
    store: &SqliteStore,
    id: &str,
    root_path: &Path,
) -> Result<ProjectId, Box<dyn std::error::Error>> {
    let project_id = ProjectId::new(id);
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: id.to_owned(),
        root_path: root_path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    Ok(project_id)
}

fn import_manager_claude(
    store: &SqliteStore,
    project_id: &ProjectId,
    session_id: &str,
    source_root: &Path,
) -> Result<ConversationId, Box<dyn std::error::Error>> {
    let outcome = store.import_terminal_session_conversation(&ImportTerminalSessionTx {
        project_id: project_id.clone(),
        kind: ConversationKind::Manager,
        worktree_id: None,
        in_tree: false,
        harness: HarnessId::parse("cc")?,
        source_session_id: HarnessSessionId::new(session_id),
        import_mode: TerminalSessionImportMode::Resume,
        source_root: source_root.to_string_lossy().into_owned(),
        history_truncated: false,
        imported_turn_count: 1,
        initial_blocks: Vec::new(),
    })?;
    Ok(outcome.conversation.id)
}

fn relative_path_from_cwd(target: &Path) -> Result<PathBuf, std::io::Error> {
    let cwd = std::env::current_dir()?;
    let depth = cwd
        .components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count();
    let mut rel = PathBuf::new();
    for _ in 0..depth {
        rel.push("..");
    }
    for component in target.components() {
        if let Component::Normal(segment) = component {
            rel.push(segment);
        }
    }
    Ok(rel)
}

#[test]
fn resolve_imported_session_mount_enforces_confinement_and_rejects_symlinks()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("beamshift-vm-import-mount")?;
    let store = SqliteStore::open(&dir.0.join("db"))?;
    let project_dir = dir.0.join("workspace/demo");
    let conv_sess = dir.0.join("sessions/conv-1");
    let agy_fork_dir = conv_sess.join("agy-state");
    fs::create_dir_all(&project_dir)?;
    fs::create_dir_all(agy_fork_dir.join("conversations"))?;
    fs::create_dir_all(agy_fork_dir.join("brain/agy-1"))?;
    fs::write(agy_fork_dir.join("conversations/agy-1.pb"), b"pb")?;

    let project_id = create_local_project(&store, "proj-vm-mount", &project_dir)?;
    let other_project_id = ProjectId::new("proj-other");
    let harnesses = build_harnesses()?;
    let agy_outcome = store.import_terminal_session_conversation(&ImportTerminalSessionTx {
        project_id: project_id.clone(),
        kind: ConversationKind::Coding,
        worktree_id: None,
        in_tree: true,
        harness: HarnessId::parse("agy")?,
        source_session_id: HarnessSessionId::new("agy-1"),
        import_mode: TerminalSessionImportMode::Fork,
        source_root: agy_fork_dir.to_string_lossy().into_owned(),
        history_truncated: false,
        imported_turn_count: 1,
        initial_blocks: Vec::new(),
    })?;
    let conv_id = agy_outcome.conversation.id;
    let env = TerminalSessionDiscoveryEnv::isolated(
        Some(dir.0.join("home")),
        Some(dir.0.join("state")),
        BTreeMap::new(),
    );
    let resolve = |pid: &ProjectId| {
        resolve_imported_session_mount(
            &store,
            &harnesses,
            conv_id,
            pid,
            &project_dir,
            &conv_sess,
            &env,
        )
    };
    let Some(ImportedSessionVmMount::RwRules(rules)) = resolve(&project_id) else {
        return Err("expected surgical AGY RwRules mount".into());
    };
    assert_eq!(rules.len(), 2);
    assert!(resolve(&other_project_id).is_none());

    let evil_dir = dir.0.join("outside/secret");
    fs::create_dir_all(evil_dir.join("conversations"))?;
    fs::write(evil_dir.join("conversations/agy-1.pb"), b"secret")?;
    let symlink_root = conv_sess.join("agy-symlink");
    symlink(&evil_dir, &symlink_root)?;
    store.update_imported_terminal_session_source_root(conv_id, &symlink_root.to_string_lossy())?;
    assert!(resolve(&project_id).is_none());

    store.update_imported_terminal_session_source_root(conv_id, &evil_dir.to_string_lossy())?;
    assert!(resolve(&project_id).is_none());
    Ok(())
}

#[test]
fn manager_imported_session_mount_uses_workspace_cwd_and_project_allowed_roots()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("bs-mgr-import-mount")?;
    let data_dir = dir.0.join("data");
    let project_dir = dir.0.join("project-alpha");
    let home_dir = dir.0.join("home");
    fs::create_dir_all(&data_dir)?;
    fs::create_dir_all(&project_dir)?;
    let cc_source = seed_claude_source(&home_dir, &project_dir, "cc-pm-1")?;

    let store = SqliteStore::open(&data_dir)?;
    let project_id = create_local_project(&store, "proj-alpha", &project_dir)?;
    let conv_id = import_manager_claude(&store, &project_id, "cc-pm-1", &cc_source)?;

    let harnesses = build_harnesses()?;
    let env = TerminalSessionDiscoveryEnv::isolated(
        Some(home_dir.clone()),
        Some(dir.0.join("state")),
        BTreeMap::new(),
    );
    let Some(ImportedSessionVmMount::RwRules(rules)) = resolve_manager_imported_session_mount(
        &store,
        &harnesses,
        conv_id,
        &project_id,
        Some(&project_dir),
        &data_dir,
        &env,
    ) else {
        return Err("expected Claude RwRules mount for imported Manager conversation".into());
    };
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].host_src, fs::canonicalize(&cc_source)?);
    let expected_workspace =
        canonicalize_existing_ancestor(&super::workspace_dir_for(&data_dir, conv_id));
    assert_eq!(
        rules[0].namespace_dst,
        home_dir
            .join(".claude/projects")
            .join(claude_project_slug(&expected_workspace))
    );
    Ok(())
}

#[test]
fn manager_imported_session_mount_refuses_mismatched_project_and_moved_conversation()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("bs-mgr-import-mismatch")?;
    let data_dir = dir.0.join("data");
    let alpha_dir = dir.0.join("project-alpha");
    let beta_dir = dir.0.join("project-beta");
    let home_dir = dir.0.join("home");
    fs::create_dir_all(&data_dir)?;
    fs::create_dir_all(&alpha_dir)?;
    fs::create_dir_all(&beta_dir)?;
    let cc_source = seed_claude_source(&home_dir, &alpha_dir, "cc-pm-move")?;

    let store = SqliteStore::open(&data_dir)?;
    let alpha_id = create_local_project(&store, "proj-alpha", &alpha_dir)?;
    let beta_id = create_local_project(&store, "proj-beta", &beta_dir)?;
    let conv_id = import_manager_claude(&store, &alpha_id, "cc-pm-move", &cc_source)?;

    let harnesses = build_harnesses()?;
    let env = TerminalSessionDiscoveryEnv::isolated(
        Some(home_dir),
        Some(dir.0.join("state")),
        BTreeMap::new(),
    );

    assert!(
        resolve_manager_imported_session_mount(
            &store,
            &harnesses,
            conv_id,
            &beta_id,
            Some(&alpha_dir),
            &data_dir,
            &env,
        )
        .is_none()
    );

    let moved = store.move_conversation(&alpha_id, conv_id, &beta_id)?;
    assert_eq!(moved.conversation.project_id, Some(beta_id.clone()));
    assert!(
        resolve_manager_imported_session_mount(
            &store,
            &harnesses,
            conv_id,
            &beta_id,
            Some(&beta_dir),
            &data_dir,
            &env,
        )
        .is_none()
    );
    Ok(())
}

#[test]
fn manager_imported_session_mount_validates_worktrees_and_never_uses_unvalidated_local_root()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("bs-mgr-import-wt-validate")?;
    let data_dir = dir.0.join("data");
    let local_dir = dir.0.join("project-local");
    let outside_dir = dir.0.join("outside-target");
    let home_dir = dir.0.join("home");
    fs::create_dir_all(&data_dir)?;
    fs::create_dir_all(&local_dir)?;
    fs::create_dir_all(&outside_dir)?;

    let store = SqliteStore::open(&data_dir)?;
    let project_id = create_local_project(&store, "proj-wt-sec", &local_dir)?;

    let wt_project_dir = data_dir.join("worktrees").join(project_id.as_str());
    fs::create_dir_all(&wt_project_dir)?;
    let symlink_wt_path = wt_project_dir.join("wt-symlink");
    symlink(&outside_dir, &symlink_wt_path)?;
    let valid_wt_path = wt_project_dir.join("wt-valid");
    fs::create_dir_all(&valid_wt_path)?;

    for (wt_id, wt_path) in [
        ("wt-symlink", &symlink_wt_path),
        ("wt-escaped", &outside_dir),
        ("wt-valid", &valid_wt_path),
    ] {
        let created = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new(wt_id),
            project_id: project_id.clone(),
            name: wt_id.to_owned(),
            branch: Some(String::from("main")),
            path: wt_path.to_string_lossy().into_owned(),
            is_primary: false,
        })?;
        assert_eq!(created.project_id, project_id);
    }

    let harnesses = build_harnesses()?;
    let env = TerminalSessionDiscoveryEnv::isolated(
        Some(home_dir.clone()),
        Some(dir.0.join("state")),
        BTreeMap::new(),
    );

    for (sid, rejected_root) in [
        ("cc-local-unvalidated", &local_dir),
        ("cc-symlink-wt", &symlink_wt_path),
        ("cc-escaped-wt", &outside_dir),
    ] {
        let source = seed_claude_source(&home_dir, rejected_root, sid)?;
        let conv_id = import_manager_claude(&store, &project_id, sid, &source)?;
        assert!(
            resolve_manager_imported_session_mount(
                &store,
                &harnesses,
                conv_id,
                &project_id,
                None,
                &data_dir,
                &env,
            )
            .is_none()
        );
    }

    let valid_wt_canonical = fs::canonicalize(&valid_wt_path)?;
    let valid_source = seed_claude_source(&home_dir, &valid_wt_canonical, "cc-valid-wt")?;
    let valid_conv_id = import_manager_claude(&store, &project_id, "cc-valid-wt", &valid_source)?;
    assert!(
        resolve_manager_imported_session_mount(
            &store,
            &harnesses,
            valid_conv_id,
            &project_id,
            None,
            &data_dir,
            &env,
        )
        .is_some()
    );
    Ok(())
}

#[test]
fn manager_imported_session_mount_canonicalizes_symlinked_and_relative_data_dir_stably()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new("bs-mgr-import-canon")?;
    let real_data_dir = dir.0.join("real-data");
    let link_data_dir = dir.0.join("link-data");
    let project_dir = dir.0.join("project-alpha");
    let home_dir = dir.0.join("home");
    fs::create_dir_all(&real_data_dir)?;
    symlink(&real_data_dir, &link_data_dir)?;
    fs::create_dir_all(&project_dir)?;
    let cc_source = seed_claude_source(&home_dir, &project_dir, "cc-pm-canon")?;

    let store = SqliteStore::open(&real_data_dir)?;
    let project_id = create_local_project(&store, "proj-canon", &project_dir)?;
    let conv_id = import_manager_claude(&store, &project_id, "cc-pm-canon", &cc_source)?;
    let harnesses = build_harnesses()?;
    let env = TerminalSessionDiscoveryEnv::isolated(
        Some(home_dir.clone()),
        Some(dir.0.join("state")),
        BTreeMap::new(),
    );
    let rel_link_data_dir = relative_path_from_cwd(&link_data_dir)?;
    assert!(rel_link_data_dir.is_relative());

    let resolve_for = |dd: &Path| {
        resolve_manager_imported_session_mount(
            &store,
            &harnesses,
            conv_id,
            &project_id,
            Some(&project_dir),
            dd,
            &env,
        )
    };
    let mount_symlink_before = resolve_for(&link_data_dir);
    let mount_rel_before = resolve_for(&rel_link_data_dir);

    let real_workspace = super::workspace_dir_for(&real_data_dir, conv_id);
    fs::create_dir_all(&real_workspace)?;
    let canonical_workspace = fs::canonicalize(&real_workspace)?;

    let mount_symlink_after = resolve_for(&link_data_dir);
    let mount_rel_after = resolve_for(&rel_link_data_dir);

    assert!(mount_symlink_before.is_some());
    assert_eq!(mount_symlink_before, mount_symlink_after);
    assert_eq!(mount_symlink_before, mount_rel_before);
    assert_eq!(mount_symlink_before, mount_rel_after);

    let Some(ImportedSessionVmMount::RwRules(rules)) = mount_symlink_before else {
        return Err("expected Claude RwRules mount".into());
    };
    assert_eq!(
        rules[0].namespace_dst,
        home_dir
            .join(".claude/projects")
            .join(claude_project_slug(&canonical_workspace))
    );
    Ok(())
}
