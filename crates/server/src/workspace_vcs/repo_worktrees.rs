// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use beamshift_confined_fs::resolve_or_keep;
use beamshift_core::project::ProjectId;
use beamshift_core::worktree::WorktreeId;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::git_repos::{
    CreatedWorktree, GitRepoError, WorktreeGitState, resolve_trusted_worktree_path,
    validate_branch_name,
};

use super::repo_worktrees_git::{
    WORKTREE_MANIFEST_FILENAME, WORKTREE_META_FILENAME, add_linked_repo_worktree,
    cleanup_dir_best_effort, is_checkout_dirty, prepare_private_subdir,
    remove_linked_repo_worktree, resolve_confined_repo_project_git_dir,
    rollback_materialized_repos, validate_single_segment, write_worktree_local_manifest,
    write_worktree_metadata_json,
};
use super::{WorkspaceRepoEntry, WorkspaceVcsTopology, inspect_workspace_topology_sync};

const WORKTREES_DIR_NAME: &str = "worktrees";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct RepoWorktreeMetadata {
    pub(crate) primary_root: String,
    pub(crate) branch: String,
    #[serde(default)]
    pub(crate) materialized_repos: Vec<String>,
}

#[must_use]
pub(crate) fn resolve_local_repo_manifest_root(root_path: &Path) -> Option<PathBuf> {
    if root_path.as_os_str().is_empty() || !root_path.is_dir() {
        return None;
    }
    let canonical = fs::canonicalize(root_path).ok()?;
    if !canonical.is_dir() {
        return None;
    }
    if fs::symlink_metadata(canonical.join(".git")).is_ok() {
        return None;
    }
    let repo_meta = fs::symlink_metadata(canonical.join(".repo")).ok()?;
    if repo_meta.file_type().is_symlink() || !repo_meta.is_dir() {
        return None;
    }
    Some(canonical)
}

#[must_use]
pub(crate) fn read_repo_worktree_metadata(wt_path: &Path) -> Option<RepoWorktreeMetadata> {
    let meta_path = wt_path.join(".repo").join(WORKTREE_META_FILENAME);
    let meta = fs::symlink_metadata(&meta_path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let raw = fs::read_to_string(&meta_path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub(crate) fn create_repo_worktree(
    data_dir: &Path,
    primary_root: &Path,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    branch: &str,
    requested_repos: &[String],
) -> Result<CreatedWorktree, GitRepoError> {
    validate_single_segment(project_id.as_str(), "project identifier")?;
    validate_single_segment(worktree_id.as_str(), "worktree identifier")?;
    let valid_branch = validate_branch_name(branch)?;
    let canonical_primary =
        fs::canonicalize(primary_root).map_err(|source| GitRepoError::PrepareDirectory {
            path: primary_root.to_path_buf(),
            source,
        })?;

    let topology = inspect_workspace_topology_sync(&canonical_primary);
    let manifest_repos = match topology.as_ref() {
        WorkspaceVcsTopology::RepoManifest { repos, .. } => repos.as_slice(),
        _ => {
            return Err(GitRepoError::InvalidIdentifier {
                kind: "repo manifest workspace",
            });
        }
    };

    let selected_repos =
        resolve_requested_manifest_repos(&canonical_primary, manifest_repos, requested_repos)?;

    let worktrees_root = prepare_private_subdir(data_dir, WORKTREES_DIR_NAME)?;
    let project_wt_dir = prepare_private_subdir(&worktrees_root, project_id.as_str())?;
    let wt_path = project_wt_dir.join(worktree_id.as_str());

    let initial_meta = RepoWorktreeMetadata {
        primary_root: canonical_primary.to_string_lossy().into_owned(),
        branch: valid_branch.clone(),
        materialized_repos: Vec::new(),
    };
    if let Err(err) = setup_repo_worktree_layout(&canonical_primary, &wt_path)
        .and_then(|()| write_worktree_local_manifest(&wt_path, &valid_branch, &[]))
        .and_then(|()| write_worktree_metadata_json(&wt_path, &initial_meta))
    {
        cleanup_dir_best_effort(&wt_path);
        return Err(err);
    }

    let mut materialized: Vec<(WorkspaceRepoEntry, PathBuf)> = Vec::new();
    let mut any_branch_created = false;
    for entry in selected_repos {
        let Some(repo_git_dir) =
            resolve_confined_repo_project_git_dir(&canonical_primary, &entry.rel_path)
        else {
            rollback_materialized_repos(&wt_path, &materialized);
            cleanup_dir_best_effort(&wt_path);
            return Err(GitRepoError::InvalidIdentifier {
                kind: "repository checkout",
            });
        };
        match materialize_repo_in_worktree(&canonical_primary, &wt_path, &entry.rel_path) {
            Ok((_, branch_created)) => {
                any_branch_created |= branch_created;
                materialized.push((entry, repo_git_dir));
            }
            Err(err) => {
                rollback_materialized_repos(&wt_path, &materialized);
                cleanup_dir_best_effort(&wt_path);
                return Err(err);
            }
        }
    }

    Ok(CreatedWorktree {
        path: resolve_or_keep(wt_path),
        branch_created: any_branch_created,
    })
}

pub(crate) fn materialize_repo_in_worktree(
    primary_root: &Path,
    wt_path: &Path,
    repo_rel_path: &str,
) -> Result<(PathBuf, bool), GitRepoError> {
    let canonical_primary =
        fs::canonicalize(primary_root).map_err(|source| GitRepoError::PrepareDirectory {
            path: primary_root.to_path_buf(),
            source,
        })?;
    let mut meta = read_repo_worktree_metadata(wt_path).ok_or_else(|| {
        GitRepoError::UntrustedWorktreePath {
            path: wt_path.to_path_buf(),
        }
    })?;
    let topology = inspect_workspace_topology_sync(&canonical_primary);
    let Some(entry) = topology
        .resolve_repo_for_path(repo_rel_path)
        .filter(|r| r.rel_path == repo_rel_path)
    else {
        return Err(GitRepoError::InvalidIdentifier {
            kind: "manifest repository path",
        });
    };
    let target_checkout = wt_path.join(&entry.rel_path);
    if meta.materialized_repos.iter().any(|p| p == repo_rel_path) && target_checkout.is_dir() {
        return Ok((target_checkout, false));
    }
    let repo_git_dir = resolve_confined_repo_project_git_dir(&canonical_primary, &entry.rel_path)
        .ok_or(GitRepoError::InvalidIdentifier {
        kind: "repository checkout",
    })?;
    if let Some(parent) = target_checkout.parent() {
        fs::create_dir_all(parent).map_err(|source| GitRepoError::PrepareDirectory {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    let branch_created = add_linked_repo_worktree(&repo_git_dir, &target_checkout, &meta.branch)?;

    if !meta.materialized_repos.iter().any(|p| p == repo_rel_path) {
        meta.materialized_repos.push(entry.rel_path.clone());
        meta.materialized_repos.sort();
    }
    let entries: Vec<&WorkspaceRepoEntry> = topology
        .repos()
        .iter()
        .filter(|item| meta.materialized_repos.contains(&item.rel_path))
        .collect();
    write_worktree_local_manifest(wt_path, &meta.branch, &entries)?;
    write_worktree_metadata_json(wt_path, &meta)?;
    Ok((target_checkout, branch_created))
}

#[must_use]
pub(crate) fn inspect_repo_worktree(wt_path: &Path) -> WorktreeGitState {
    let exists = fs::symlink_metadata(wt_path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir());
    if !exists {
        return WorktreeGitState {
            current_branch: None,
            dirty: false,
            exists: false,
        };
    }
    let Some(meta) = read_repo_worktree_metadata(wt_path) else {
        return WorktreeGitState {
            current_branch: None,
            dirty: false,
            exists: true,
        };
    };

    let mut dirty = false;
    for rel_path in &meta.materialized_repos {
        let checkout_dir = wt_path.join(rel_path);
        if checkout_dir.is_dir() && is_checkout_dirty(&checkout_dir) {
            dirty = true;
            break;
        }
    }

    WorktreeGitState {
        current_branch: Some(meta.branch),
        dirty,
        exists: true,
    }
}

pub(crate) fn remove_repo_worktree(
    data_dir: &Path,
    primary_root: &Path,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    wt_path: &Path,
    force: bool,
) -> Result<(), GitRepoError> {
    validate_single_segment(project_id.as_str(), "project identifier")?;
    validate_single_segment(worktree_id.as_str(), "worktree identifier")?;

    match fs::symlink_metadata(wt_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(GitRepoError::UntrustedWorktreePath {
                    path: wt_path.to_path_buf(),
                });
            }
            let canonical_wt =
                resolve_trusted_worktree_path(data_dir, project_id, worktree_id, wt_path)?;
            let canonical_primary = fs::canonicalize(primary_root).ok();
            let wt_meta = read_repo_worktree_metadata(&canonical_wt);

            if let Some(meta) = wt_meta.as_ref() {
                if !force {
                    for rel_path in &meta.materialized_repos {
                        let checkout = canonical_wt.join(rel_path);
                        if checkout.is_dir() && is_checkout_dirty(&checkout) {
                            return Err(GitRepoError::WorktreeDirty { path: checkout });
                        }
                    }
                }
                if let Some(primary) = canonical_primary.as_deref() {
                    for rel_path in &meta.materialized_repos {
                        let checkout = canonical_wt.join(rel_path);
                        if let Some(repo_git_dir) =
                            resolve_confined_repo_project_git_dir(primary, rel_path)
                        {
                            remove_linked_repo_worktree(&repo_git_dir, &checkout, force)?;
                        }
                    }
                }
            }

            let manifest_file = canonical_wt
                .join(".repo")
                .join("local_manifests")
                .join(WORKTREE_MANIFEST_FILENAME);
            if manifest_file.exists()
                && let Err(err) = fs::remove_file(&manifest_file)
            {
                warn!(
                    path = %manifest_file.display(),
                    %err,
                    "failed to remove worktree local manifest file"
                );
            }
            fs::remove_dir_all(&canonical_wt).map_err(|source| GitRepoError::PrepareDirectory {
                path: canonical_wt,
                source,
            })?;
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if !force {
                return Err(GitRepoError::WorktreeMissing {
                    path: wt_path.to_path_buf(),
                });
            }
        }
        Err(_) => {
            return Err(GitRepoError::UntrustedWorktreePath {
                path: wt_path.to_path_buf(),
            });
        }
    }

    Ok(())
}

fn resolve_requested_manifest_repos(
    canonical_primary: &Path,
    manifest_repos: &[WorkspaceRepoEntry],
    requested_repos: &[String],
) -> Result<Vec<WorkspaceRepoEntry>, GitRepoError> {
    if requested_repos.is_empty() {
        if manifest_repos.len() == 1
            && let Some(only) = manifest_repos.first()
            && resolve_confined_repo_project_git_dir(canonical_primary, &only.rel_path).is_some()
        {
            return Ok(vec![only.clone()]);
        }
        return Ok(Vec::new());
    }

    let mut seen = BTreeSet::new();
    let mut selected = Vec::with_capacity(requested_repos.len());
    for raw in requested_repos {
        let trimmed = raw.trim().trim_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        let Some(entry) = manifest_repos.iter().find(|r| r.rel_path == trimmed) else {
            return Err(GitRepoError::InvalidIdentifier {
                kind: "manifest repository path",
            });
        };
        if seen.insert(entry.rel_path.clone()) {
            selected.push(entry.clone());
        }
    }
    Ok(selected)
}

fn setup_repo_worktree_layout(
    canonical_primary: &Path,
    wt_path: &Path,
) -> Result<(), GitRepoError> {
    let wt_repo_dir = wt_path.join(".repo");
    let wt_local_manifests = wt_repo_dir.join("local_manifests");
    fs::create_dir_all(&wt_local_manifests).map_err(|source| GitRepoError::PrepareDirectory {
        path: wt_local_manifests.clone(),
        source,
    })?;

    let primary_repo = canonical_primary.join(".repo");
    for shared_name in ["manifests", "manifest.xml", "projects", "project-objects"] {
        let src = primary_repo.join(shared_name);
        if fs::symlink_metadata(&src).is_ok() {
            let dst = wt_repo_dir.join(shared_name);
            symlink(&src, &dst)
                .map_err(|source| GitRepoError::PrepareDirectory { path: dst, source })?;
        }
    }

    let primary_local = primary_repo.join("local_manifests");
    if let Ok(read_dir) = fs::read_dir(&primary_local) {
        for entry in read_dir.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let is_xml = Path::new(name_str)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"));
            if !is_xml || name_str == WORKTREE_MANIFEST_FILENAME {
                continue;
            }
            let src = primary_local.join(name_str);
            let dst = wt_local_manifests.join(name_str);
            if let Err(err) = symlink(&src, &dst) {
                warn!(
                    src = %src.display(),
                    dst = %dst.display(),
                    %err,
                    "failed to link primary local manifest into worktree"
                );
            }
        }
    }
    Ok(())
}
