// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
#[path = "imported_mount_tests.rs"]
mod tests;

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

use beamshift_core::imported_terminal_session::ImportedTerminalSessionStore;
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_core::worktree::WorktreeStore;
use beamshift_harness::{
    ImportedSessionVmMount, ImportedSessionVmMountRequest, TerminalSessionDiscoveryEnv,
    resolve_confined_dir,
};
use beamshift_store::SqliteStore;
use tracing::warn;

use super::{
    ProjectMountDir, conversation_dir_name, path_has_control_chars, validate_project_mount,
    workspace_dir_for,
};
use crate::harness_policy::HarnessPolicy;

struct ImportedMountResolveInput<'a> {
    store: &'a SqliteStore,
    harnesses: &'a HarnessPolicy,
    conv_id: ConversationId,
    project_id: &'a ProjectId,
    guest_launch_dir: &'a Path,
    allowed_project_paths: &'a [PathBuf],
    conv_session_dir: &'a Path,
    env: &'a TerminalSessionDiscoveryEnv,
}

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

fn canonicalize_existing_ancestor(path: &Path) -> PathBuf {
    let absolute = if path.is_relative() {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    } else {
        path.to_path_buf()
    };
    let mut current = absolute.as_path();
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(current) {
            let mut resolved = canonical;
            for segment in tail.iter().rev() {
                resolved.push(segment);
            }
            return resolved;
        }
        let Some(name) = current.file_name() else {
            return absolute;
        };
        tail.push(name.to_os_string());
        let Some(parent) = current.parent() else {
            return absolute;
        };
        current = parent;
    }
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

fn resolve_imported_session_mount_with_paths(
    input: &ImportedMountResolveInput<'_>,
) -> Option<ImportedSessionVmMount> {
    let record = match input.store.get_imported_terminal_session(input.conv_id) {
        Ok(record) => record?,
        Err(err) => {
            warn!(
                conversation_id = input.conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to query imported terminal session record for VM mount"
            );
            return None;
        }
    };
    if record.project_id != *input.project_id {
        warn!(
            conversation_id = input.conv_id.as_i64(),
            expected_project_id = input.project_id.as_str(),
            record_project_id = record.project_id.as_str(),
            "refusing imported session mount with mismatched project_id"
        );
        return None;
    }
    let source_root = Path::new(&record.source_root);
    if !is_real_non_symlink_dir(source_root) {
        warn!(
            conversation_id = input.conv_id.as_i64(),
            source_root = %source_root.display(),
            "ignoring invalid, symlinked, or missing imported session source_root"
        );
        return None;
    }
    if !is_allowed_imported_source_root(
        input.harnesses,
        &record.harness,
        source_root,
        input.allowed_project_paths,
        input.conv_session_dir,
        input.env,
    ) {
        warn!(
            conversation_id = input.conv_id.as_i64(),
            source_root = %source_root.display(),
            "refusing imported session source_root outside allowed harness and conversation roots"
        );
        return None;
    }
    let mount = input.harnesses.imported_session_vm_mount(
        &record.harness,
        &ImportedSessionVmMountRequest {
            session_id: record.source_session_id.as_str(),
            source_root,
            coding_project_dir: input.guest_launch_dir,
            env: input.env,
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
    project_id: &ProjectId,
    coding_project_dir: &Path,
    conv_session_dir: &Path,
    env: &TerminalSessionDiscoveryEnv,
) -> Option<ImportedSessionVmMount> {
    let allowed = [coding_project_dir.to_path_buf()];
    let canonical_session_dir = canonicalize_existing_ancestor(conv_session_dir);
    resolve_imported_session_mount_with_paths(&ImportedMountResolveInput {
        store,
        harnesses,
        conv_id,
        project_id,
        guest_launch_dir: coding_project_dir,
        allowed_project_paths: &allowed,
        conv_session_dir: &canonical_session_dir,
        env,
    })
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
    match store.list_worktrees(project_id) {
        Ok(worktrees) => {
            for wt in worktrees {
                let mount_dir = ProjectMountDir::ManagedWorktree {
                    worktree_id: wt.id,
                    path: PathBuf::from(wt.path),
                };
                if let Some(validated_wt) = validate_project_mount(&mount_dir, project_id, data_dir)
                    && !allowed_paths.contains(&validated_wt)
                {
                    allowed_paths.push(validated_wt);
                }
            }
        }
        Err(err) => {
            warn!(
                project_id = project_id.as_str(),
                error = &err as &dyn Error,
                "failed to list project worktrees while resolving imported Manager session mount"
            );
        }
    }
    let guest_launch_dir = canonicalize_existing_ancestor(&workspace_dir_for(data_dir, conv_id));
    let conv_session_dir = canonicalize_existing_ancestor(
        &data_dir
            .join("sessions")
            .join(conversation_dir_name(conv_id)),
    );
    resolve_imported_session_mount_with_paths(&ImportedMountResolveInput {
        store,
        harnesses,
        conv_id,
        project_id,
        guest_launch_dir: &guest_launch_dir,
        allowed_project_paths: &allowed_paths,
        conv_session_dir: &conv_session_dir,
        env,
    })
}
