// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use beamshift_core::imported_terminal_session::ImportedTerminalSessionStore;
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::{ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::worktree::WorktreeStore;
use beamshift_harness::{
    ImportedSessionVmMount, ImportedSessionVmMountRequest, TerminalSessionDiscoveryEnv,
    resolve_confined_dir,
};
use beamshift_store::SqliteStore;
use tracing::warn;

use super::{conversation_dir_name, path_has_control_chars, workspace_dir_for};
use crate::harness_policy::HarnessPolicy;

fn is_real_non_symlink_dir(path: &Path) -> bool {
    path.is_absolute()
        && !path_has_control_chars(path)
        && fs::symlink_metadata(path)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir())
}

fn is_real_non_symlink_entry(path: &Path) -> bool {
    path.is_absolute()
        && !path_has_control_chars(path)
        && fs::symlink_metadata(path)
            .is_ok_and(|meta| !meta.file_type().is_symlink() && (meta.is_file() || meta.is_dir()))
}

fn is_allowed_imported_source_root(
    harnesses: &HarnessPolicy,
    harness: &beamshift_contracts::HarnessId,
    source_root: &Path,
    allowed_project_paths: &[PathBuf],
    conv_session_dir: &Path,
    env: &TerminalSessionDiscoveryEnv,
) -> bool {
    if resolve_confined_dir(conv_session_dir, source_root).is_some() {
        return true;
    }
    harnesses
        .allowed_terminal_session_source_roots(harness, allowed_project_paths, env)
        .into_iter()
        .any(|allowed_root| resolve_confined_dir(&allowed_root, source_root).is_some())
}

pub(super) fn resolve_imported_session_mount_with_paths(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    conv_id: ConversationId,
    guest_launch_dir: &Path,
    allowed_project_paths: &[PathBuf],
    conv_session_dir: &Path,
    env: &TerminalSessionDiscoveryEnv,
) -> Option<ImportedSessionVmMount> {
    let record = match store.get_imported_terminal_session(conv_id) {
        Ok(record) => record?,
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to query imported terminal session record for VM mount"
            );
            return None;
        }
    };
    let source_root = Path::new(&record.source_root);
    if !is_real_non_symlink_dir(source_root) {
        warn!(
            conversation_id = conv_id.as_i64(),
            source_root = %source_root.display(),
            "ignoring invalid, symlinked, or missing imported session source_root"
        );
        return None;
    }
    if !is_allowed_imported_source_root(
        harnesses,
        &record.harness,
        source_root,
        allowed_project_paths,
        conv_session_dir,
        env,
    ) {
        warn!(
            conversation_id = conv_id.as_i64(),
            source_root = %source_root.display(),
            "refusing imported session source_root outside allowed harness and conversation roots"
        );
        return None;
    }
    let mount = harnesses.imported_session_vm_mount(
        &record.harness,
        &ImportedSessionVmMountRequest {
            session_id: record.source_session_id.as_str(),
            source_root,
            coding_project_dir: guest_launch_dir,
            env,
        },
    )?;
    match &mount {
        ImportedSessionVmMount::ReplaceSessionDir { host_dir } => {
            is_real_non_symlink_dir(host_dir).then_some(mount)
        }
        ImportedSessionVmMount::RwShare {
            host_src,
            guest_dst,
        } => (is_real_non_symlink_dir(host_src)
            && guest_dst.is_absolute()
            && !path_has_control_chars(guest_dst))
        .then_some(mount),
        ImportedSessionVmMount::RwRules(rules) => (!rules.is_empty()
            && rules.iter().all(|rule| {
                rule.namespace_dst.is_absolute()
                    && !path_has_control_chars(&rule.namespace_dst)
                    && is_real_non_symlink_entry(&rule.host_src)
            }))
        .then_some(mount),
    }
}

pub(super) fn resolve_imported_session_mount(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    conv_id: ConversationId,
    coding_project_dir: &Path,
    conv_session_dir: &Path,
    env: &TerminalSessionDiscoveryEnv,
) -> Option<ImportedSessionVmMount> {
    let allowed = [coding_project_dir.to_path_buf()];
    resolve_imported_session_mount_with_paths(
        store,
        harnesses,
        conv_id,
        coding_project_dir,
        &allowed,
        conv_session_dir,
        env,
    )
}

pub(super) fn resolve_manager_imported_session_mount(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    conv_id: ConversationId,
    project_id: &ProjectId,
    validated_project_dir: Option<&Path>,
    data_dir: &Path,
    env: &TerminalSessionDiscoveryEnv,
) -> Option<ImportedSessionVmMount> {
    let mut allowed_paths = Vec::new();
    if let Some(dir) = validated_project_dir {
        allowed_paths.push(dir.to_path_buf());
    }
    if let Ok(Some(project)) = store.get_explicit_project(project_id)
        && project.source_kind == ProjectSourceKind::Local
    {
        let root = PathBuf::from(&project.root_path);
        if !allowed_paths.contains(&root) {
            allowed_paths.push(root);
        }
    }
    if let Ok(worktrees) = store.list_worktrees(project_id) {
        for wt in worktrees {
            let wt_path = PathBuf::from(wt.path);
            if !allowed_paths.contains(&wt_path) {
                allowed_paths.push(wt_path);
            }
        }
    }
    let guest_launch_dir = workspace_dir_for(data_dir, conv_id);
    let conv_session_dir = data_dir
        .join("sessions")
        .join(conversation_dir_name(conv_id));
    resolve_imported_session_mount_with_paths(
        store,
        harnesses,
        conv_id,
        &guest_launch_dir,
        &allowed_paths,
        &conv_session_dir,
        env,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use beamshift_contracts::HarnessId;
    use beamshift_core::imported_terminal_session::{
        ImportTerminalSessionTx, ImportedTerminalSessionStore, TerminalSessionImportMode,
    };
    use beamshift_core::ledger::ConversationKind;
    use beamshift_core::manager_session::HarnessSessionId;
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_harness::{HarnessManifest, ImportedSessionVmMount, TerminalSessionDiscoveryEnv};
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use super::resolve_manager_imported_session_mount;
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

    #[test]
    fn manager_imported_session_mount_uses_workspace_cwd_and_project_allowed_roots()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new("bs-mgr-import-mount")?;
        let data_dir = dir.0.join("data");
        let project_dir = dir.0.join("project-alpha");
        let home_dir = dir.0.join("home");
        fs::create_dir_all(&data_dir)?;
        fs::create_dir_all(&project_dir)?;
        let project_str = project_dir.to_string_lossy();
        let project_slug: String = project_str
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let cc_source = home_dir.join(".claude/projects").join(project_slug);
        fs::create_dir_all(&cc_source)?;
        fs::write(cc_source.join("cc-pm-1.jsonl"), "{}\n")?;

        let store = SqliteStore::open(&data_dir)?;
        let project_id = ProjectId::new("proj-alpha");
        let created = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Alpha"),
            root_path: project_dir.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        let outcome = store.import_terminal_session_conversation(&ImportTerminalSessionTx {
            project_id: project_id.clone(),
            kind: ConversationKind::Manager,
            worktree_id: None,
            in_tree: false,
            harness: HarnessId::parse("cc")?,
            source_session_id: HarnessSessionId::new("cc-pm-1"),
            import_mode: TerminalSessionImportMode::Resume,
            source_root: cc_source.to_string_lossy().into_owned(),
            history_truncated: false,
            imported_turn_count: 1,
            initial_blocks: Vec::new(),
        })?;

        let manifest = HarnessManifest::from_nonfree_flags(BTreeMap::new(), BTreeMap::new());
        let harnesses =
            HarnessPolicy::new(Arc::new(beamshift_harnesses::load_harness_layer(manifest)?));
        let env = TerminalSessionDiscoveryEnv::isolated(
            Some(home_dir.clone()),
            Some(dir.0.join("state")),
            BTreeMap::new(),
        );
        let Some(ImportedSessionVmMount::RwRules(rules)) = resolve_manager_imported_session_mount(
            &store,
            &harnesses,
            outcome.conversation.id,
            &project_id,
            Some(&project_dir),
            &data_dir,
            &env,
        ) else {
            return Err("expected Claude RwRules mount for imported Manager conversation".into());
        };
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].host_src, fs::canonicalize(&cc_source)?);
        let workspace_dir = super::workspace_dir_for(&data_dir, outcome.conversation.id);
        let expected_slug: String = workspace_dir
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        assert_eq!(
            rules[0].namespace_dst,
            home_dir.join(".claude/projects").join(expected_slug)
        );
        Ok(())
    }
}
