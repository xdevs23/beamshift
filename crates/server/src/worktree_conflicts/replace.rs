// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io;
use std::path::Path;

use beamshift_contracts::{PathConflictDetails, PathConflictKindWire};
use beamshift_core::worktree::{ProjectWorktree, WorktreeId, WorktreeStore};
use tracing::warn;
use uuid::Uuid;

use super::{ResolvedWorktreeCreate, WorktreeCreateTarget, create_fresh_worktree};
use crate::api::ApiError;
use crate::git_repos::{self, GitRepoError, ProjectWorktreeBackend};
use crate::workspace_vcs::repo_worktrees;
use crate::worktrees_api::map_git_repo_error;

fn prevalidate_worktree_creation(
    target: &WorktreeCreateTarget<'_>,
    ignore_path: Option<&Path>,
) -> Result<Vec<ProjectWorktree>, ApiError> {
    let valid_branch =
        git_repos::validate_branch_name(target.branch).map_err(|err| map_git_repo_error(&err))?;
    let tracked = target
        .store
        .list_worktrees(&target.project.id)
        .map_err(ApiError::from_store)?;
    if tracked
        .iter()
        .any(|wt| wt.branch.as_deref() == Some(valid_branch.as_str()))
    {
        return Err(ApiError::conflict(
            "branch_already_checked_out",
            format!("A tracked worktree already exists for branch '{valid_branch}'."),
        ));
    }
    match target.backend {
        ProjectWorktreeBackend::SingleGit(bare_repo) => {
            if git_repos::is_branch_checked_out_elsewhere(bare_repo, &valid_branch, ignore_path)
                .map_err(|err| map_git_repo_error(&err))?
            {
                return Err(ApiError::conflict(
                    "branch_already_checked_out",
                    format!("Branch '{valid_branch}' is already checked out in another worktree."),
                ));
            }
        }
        ProjectWorktreeBackend::RepoManifest(repo_root) => {
            repo_worktrees::prevalidate_repo_worktree_request(
                repo_root,
                &valid_branch,
                target.repo_paths,
            )
            .map_err(|err| map_git_repo_error(&err))?;
        }
    }
    Ok(tracked)
}

fn allocate_fresh_worktree_id(
    project_wt_dir: &Path,
    existing_id: &WorktreeId,
    tracked_worktrees: &[ProjectWorktree],
) -> Result<WorktreeId, ApiError> {
    loop {
        let [b0, b1, b2, b3, ..] = *Uuid::new_v4().as_bytes();
        let candidate = WorktreeId::new(format!(
            "{}-{b0:02x}{b1:02x}{b2:02x}{b3:02x}",
            existing_id.as_str()
        ));
        if candidate == *existing_id || tracked_worktrees.iter().any(|wt| wt.id == candidate) {
            continue;
        }
        let candidate_path = project_wt_dir.join(candidate.as_str());
        match fs::symlink_metadata(&candidate_path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => {}
            Err(source) => {
                return Err(map_git_repo_error(&GitRepoError::PrepareDirectory {
                    path: candidate_path,
                    source,
                }));
            }
        }
    }
}

pub(super) fn move_aside_and_create_worktree(
    target: &WorktreeCreateTarget<'_>,
    project_wt_dir: &Path,
    existing_id: &WorktreeId,
    canonical_wt: &Path,
) -> Result<ResolvedWorktreeCreate, ApiError> {
    let tracked = prevalidate_worktree_creation(target, Some(canonical_wt))?;
    let fresh_id = allocate_fresh_worktree_id(project_wt_dir, existing_id, &tracked)?;

    let backup_path = git_repos::move_aside_confined_dir(project_wt_dir, existing_id.as_str())
        .map_err(|err| map_git_repo_error(&err))?;
    match target.backend {
        ProjectWorktreeBackend::SingleGit(bare_repo) => {
            git_repos::prune_worktrees_best_effort(bare_repo);
        }
        ProjectWorktreeBackend::RepoManifest(repo_root) => {
            repo_worktrees::prune_repo_worktree_links(repo_root, &backup_path);
        }
    }

    let created = match create_fresh_worktree(
        target.data_dir,
        target.backend,
        &target.project.id,
        &fresh_id,
        target.branch,
        target.repo_paths,
    ) {
        Ok(created) => created,
        Err(err) => {
            if let Err(restore_err) = fs::rename(&backup_path, canonical_wt) {
                warn!(
                    backup = %backup_path.display(),
                    target = %canonical_wt.display(),
                    %restore_err,
                    "failed to restore moved-aside folder after worktree creation failure"
                );
            }
            return Err(err);
        }
    };

    let backup_str =
        git_repos::path_to_utf8(&backup_path).map_err(|err| map_git_repo_error(&err))?;
    Ok(ResolvedWorktreeCreate {
        worktree_id: fresh_id,
        path: created.path,
        branch: target.branch.to_owned(),
        branch_created: created.branch_created,
        moved_aside_path: Some(backup_str),
        convert_staging_dir: None,
    })
}

pub(super) fn delete_and_create_worktree(
    target: &WorktreeCreateTarget<'_>,
    details: &PathConflictDetails,
    existing_id: &WorktreeId,
    canonical_wt: &Path,
) -> Result<ResolvedWorktreeCreate, ApiError> {
    let tracked = prevalidate_worktree_creation(target, Some(canonical_wt))?;
    if details.is_dirty && !target.force {
        return Err(ApiError::conflict(
            "worktree_dirty",
            "Worktree has uncommitted or untracked changes. Confirm force delete to replace it.",
        ));
    }

    if details.kind == PathConflictKindWire::ManagedWorktree {
        git_repos::remove_backend_worktree(
            target.data_dir,
            target.backend,
            &target.project.id,
            existing_id,
            canonical_wt,
            target.force,
        )
        .map_err(|err| map_git_repo_error(&err))?;
    } else {
        let trusted = git_repos::resolve_trusted_worktree_path(
            target.data_dir,
            &target.project.id,
            existing_id,
            canonical_wt,
        )
        .map_err(|err| map_git_repo_error(&err))?;
        fs::remove_dir_all(&trusted).map_err(|source| {
            map_git_repo_error(&GitRepoError::PrepareDirectory {
                path: trusted,
                source,
            })
        })?;
        if let ProjectWorktreeBackend::SingleGit(bare_repo) = target.backend {
            git_repos::prune_worktrees_best_effort(bare_repo);
        }
    }

    let fresh_id =
        super::resolve_non_colliding_worktree_id(&target.project.id, target.id_key, &tracked);
    let created = create_fresh_worktree(
        target.data_dir,
        target.backend,
        &target.project.id,
        &fresh_id,
        target.branch,
        target.repo_paths,
    )?;
    Ok(ResolvedWorktreeCreate {
        worktree_id: fresh_id,
        path: created.path,
        branch: target.branch.to_owned(),
        branch_created: created.branch_created,
        moved_aside_path: None,
        convert_staging_dir: None,
    })
}
