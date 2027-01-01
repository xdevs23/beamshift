// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use beamshift_confined_fs::{ConfinedRoot, resolve_or_keep};
use beamshift_core::project::ProjectId;
use beamshift_core::worktree::WorktreeId;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::git_repos::{
    CreatedWorktree, GitRepoError, WorktreeGitState, resolve_trusted_worktree_path,
    validate_branch_name,
};

use super::repo_manifest_fs::normalize_repo_rel_path;
use super::repo_worktrees_git::{
    ConfinedWorktreeCheckout, WORKTREE_MANIFEST_FILENAME, WORKTREE_META_FILENAME,
    add_linked_repo_worktree, cleanup_dir_best_effort, is_checkout_dirty, prepare_private_subdir,
    remove_linked_repo_worktree, resolve_confined_repo_project_git_dir,
    resolve_confined_worktree_checkout, resolve_requested_manifest_repos,
    rollback_materialized_repos, setup_repo_worktree_layout, validate_single_segment,
    write_worktree_local_manifest, write_worktree_metadata_json,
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
pub(crate) fn has_repo_worktree_metadata_file(wt_path: &Path) -> bool {
    fs::symlink_metadata(wt_path.join(".repo").join(WORKTREE_META_FILENAME)).is_ok()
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
    let dot_repo = wt_path.join(".repo");
    let dot_repo_meta = fs::symlink_metadata(&dot_repo).ok()?;
    if dot_repo_meta.file_type().is_symlink() || !dot_repo_meta.is_dir() {
        return None;
    }
    let meta_path = dot_repo.join(WORKTREE_META_FILENAME);
    let meta = fs::symlink_metadata(&meta_path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let raw = fs::read_to_string(&meta_path).ok()?;
    let parsed: RepoWorktreeMetadata = serde_json::from_str(&raw).ok()?;
    validate_worktree_metadata(parsed)
}

fn validate_worktree_metadata(mut meta: RepoWorktreeMetadata) -> Option<RepoWorktreeMetadata> {
    if meta.primary_root.trim().is_empty() || meta.primary_root.chars().any(char::is_control) {
        return None;
    }
    if validate_branch_name(&meta.branch).is_err() {
        return None;
    }
    let mut normalized_repos = Vec::with_capacity(meta.materialized_repos.len());
    for raw_rel in &meta.materialized_repos {
        let normalized = normalize_repo_rel_path(raw_rel).ok()?;
        normalized_repos.push(normalized);
    }
    meta.materialized_repos = normalized_repos;
    Some(meta)
}

pub(crate) fn prune_repo_worktree_links(primary_root: &Path, moved_wt_path: &Path) {
    let Ok(canonical_primary) = fs::canonicalize(primary_root) else {
        return;
    };
    let Some(meta) = read_repo_worktree_metadata(moved_wt_path) else {
        return;
    };
    for rel_path in &meta.materialized_repos {
        if let Some(repo_git_dir) =
            resolve_confined_repo_project_git_dir(&canonical_primary, rel_path)
        {
            crate::git_repos::prune_worktrees_best_effort(&repo_git_dir);
        }
    }
}

pub(crate) fn prevalidate_repo_worktree_request(
    primary_root: &Path,
    branch: &str,
    requested_repos: &[String],
) -> Result<(), GitRepoError> {
    drop(validate_branch_name(branch)?);
    let canonical_primary =
        fs::canonicalize(primary_root).map_err(|source| GitRepoError::PrepareDirectory {
            path: primary_root.to_path_buf(),
            source,
        })?;
    let topology = inspect_workspace_topology_sync(&canonical_primary);
    let manifest_repos = match topology.as_ref() {
        WorkspaceVcsTopology::RepoManifest {
            repos,
            parse_error: None,
            ..
        } => repos.as_slice(),
        _ => {
            return Err(GitRepoError::InvalidIdentifier {
                kind: "repo manifest workspace",
            });
        }
    };
    let selected =
        resolve_requested_manifest_repos(&canonical_primary, manifest_repos, requested_repos)?;
    for entry in &selected {
        if resolve_confined_repo_project_git_dir(&canonical_primary, &entry.rel_path).is_none() {
            return Err(GitRepoError::InvalidIdentifier {
                kind: "repository checkout",
            });
        }
    }
    Ok(())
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
        WorkspaceVcsTopology::RepoManifest {
            repos,
            parse_error: None,
            ..
        } => repos.as_slice(),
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

pub(crate) fn recreate_repo_worktree(
    data_dir: &Path,
    primary_root: &Path,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    expected_path: &Path,
    branch: &str,
) -> Result<CreatedWorktree, GitRepoError> {
    validate_single_segment(project_id.as_str(), "project identifier")?;
    validate_single_segment(worktree_id.as_str(), "worktree identifier")?;
    let worktrees_root = prepare_private_subdir(data_dir, WORKTREES_DIR_NAME)?;
    let project_wt_dir = prepare_private_subdir(&worktrees_root, project_id.as_str())?;
    let managed_path = resolve_or_keep(project_wt_dir.join(worktree_id.as_str()));
    if resolve_or_keep(expected_path.to_path_buf()) != managed_path {
        return Err(GitRepoError::UntrustedWorktreePath {
            path: expected_path.to_path_buf(),
        });
    }
    match fs::symlink_metadata(&managed_path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Ok(_) | Err(_) => {
            return Err(GitRepoError::UntrustedWorktreePath { path: managed_path });
        }
    }
    create_repo_worktree(data_dir, primary_root, project_id, worktree_id, branch, &[])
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
    let canonical_wt =
        fs::canonicalize(wt_path).map_err(|source| GitRepoError::PrepareDirectory {
            path: wt_path.to_path_buf(),
            source,
        })?;
    let mut meta = read_repo_worktree_metadata(&canonical_wt).ok_or_else(|| {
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
    let target_checkout = match resolve_confined_worktree_checkout(&canonical_wt, &entry.rel_path) {
        ConfinedWorktreeCheckout::Present(existing) => {
            if meta.materialized_repos.iter().any(|p| p == &entry.rel_path) {
                return Ok((existing, false));
            }
            existing
        }
        ConfinedWorktreeCheckout::Missing(path) => path,
        ConfinedWorktreeCheckout::Escaped => {
            return Err(GitRepoError::UntrustedWorktreePath {
                path: canonical_wt.join(&entry.rel_path),
            });
        }
    };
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

    if !meta.materialized_repos.iter().any(|p| p == &entry.rel_path) {
        meta.materialized_repos.push(entry.rel_path.clone());
        meta.materialized_repos.sort();
    }
    let entries: Vec<&WorkspaceRepoEntry> = topology
        .repos()
        .iter()
        .filter(|item| meta.materialized_repos.contains(&item.rel_path))
        .collect();
    write_worktree_local_manifest(&canonical_wt, &meta.branch, &entries)?;
    write_worktree_metadata_json(&canonical_wt, &meta)?;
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
    let Ok(canonical_wt) = fs::canonicalize(wt_path) else {
        return WorktreeGitState {
            current_branch: None,
            dirty: true,
            exists: true,
        };
    };
    let Some(meta) = read_repo_worktree_metadata(&canonical_wt) else {
        return WorktreeGitState {
            current_branch: None,
            dirty: true,
            exists: true,
        };
    };

    let mut dirty = false;
    for rel_path in &meta.materialized_repos {
        match resolve_confined_worktree_checkout(&canonical_wt, rel_path) {
            ConfinedWorktreeCheckout::Present(checkout_dir) => {
                if is_checkout_dirty(&checkout_dir) {
                    dirty = true;
                    break;
                }
            }
            ConfinedWorktreeCheckout::Missing(_) => {}
            ConfinedWorktreeCheckout::Escaped => {
                dirty = true;
                break;
            }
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

            if wt_meta.is_none() && !force {
                return Err(GitRepoError::WorktreeDirty { path: canonical_wt });
            }

            if let Some(meta) = wt_meta.as_ref() {
                if !force {
                    for rel_path in &meta.materialized_repos {
                        match resolve_confined_worktree_checkout(&canonical_wt, rel_path) {
                            ConfinedWorktreeCheckout::Present(checkout) => {
                                if is_checkout_dirty(&checkout) {
                                    return Err(GitRepoError::WorktreeDirty { path: checkout });
                                }
                            }
                            ConfinedWorktreeCheckout::Missing(_) => {}
                            ConfinedWorktreeCheckout::Escaped => {
                                return Err(GitRepoError::UntrustedWorktreePath {
                                    path: canonical_wt.join(rel_path),
                                });
                            }
                        }
                    }
                }
                if let Some(primary) = canonical_primary.as_deref() {
                    for rel_path in &meta.materialized_repos {
                        let checkout =
                            match resolve_confined_worktree_checkout(&canonical_wt, rel_path) {
                                ConfinedWorktreeCheckout::Present(path)
                                | ConfinedWorktreeCheckout::Missing(path) => path,
                                ConfinedWorktreeCheckout::Escaped => {
                                    if !force {
                                        return Err(GitRepoError::UntrustedWorktreePath {
                                            path: canonical_wt.join(rel_path),
                                        });
                                    }
                                    continue;
                                }
                            };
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

pub(crate) fn remove_local_repo_project_worktrees(
    data_dir: &Path,
    project_id: &ProjectId,
    primary_root: &Path,
    protected_roots: &[PathBuf],
) {
    if validate_single_segment(project_id.as_str(), "project identifier").is_err() {
        warn!(
            %project_id,
            "refused to remove local .repo project worktrees with invalid project identifier"
        );
        return;
    }
    let worktrees_root = data_dir.join(WORKTREES_DIR_NAME);
    let Ok(wt_root) = ConfinedRoot::open(&worktrees_root) else {
        return;
    };
    let expected_wt_dir = wt_root.as_path().join(project_id.as_str());
    let Ok(resolved_dir) = wt_root.resolve_dir_nofollow(Path::new(project_id.as_str())) else {
        return;
    };
    if resolved_dir != expected_wt_dir {
        return;
    }
    if let Ok(entries) = fs::read_dir(&expected_wt_dir) {
        for entry in entries.flatten() {
            let wt_path = entry.path();
            if crate::git_repos::path_overlaps_any(&wt_path, protected_roots) {
                continue;
            }
            let Some(wt_name) = entry.file_name().into_string().ok() else {
                continue;
            };
            let wt_id = WorktreeId::new(wt_name);
            match fs::symlink_metadata(&wt_path) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {
                    if let Err(err) = remove_repo_worktree(
                        data_dir,
                        primary_root,
                        project_id,
                        &wt_id,
                        &wt_path,
                        true,
                    ) {
                        warn!(
                            path = %wt_path.display(),
                            %err,
                            "failed to remove .repo worktree during project deletion"
                        );
                    }
                }
                Ok(_) => {
                    if let Err(err) = fs::remove_file(&wt_path) {
                        warn!(
                            path = %wt_path.display(),
                            %err,
                            "failed to remove file in .repo worktrees directory during project deletion"
                        );
                    }
                }
                Err(_) => {}
            }
        }
    }
    if let Err(err) = fs::remove_dir(&expected_wt_dir)
        && err.kind() != io::ErrorKind::DirectoryNotEmpty
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %expected_wt_dir.display(),
            %err,
            "failed to remove local .repo project worktrees directory"
        );
    }
}
