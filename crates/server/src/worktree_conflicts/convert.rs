// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use beamshift_core::worktree::WorktreeId;
use tracing::warn;
use uuid::Uuid;

use super::{ResolvedWorktreeCreate, WorktreeCreateTarget, create_fresh_worktree};
use crate::api::ApiError;
use crate::git_repos::{self, GitRepoError, ProjectWorktreeBackend};
use crate::workspace_vcs::repo_worktrees;
use crate::worktrees_api::map_git_repo_error;

pub(super) fn convert_existing_dir_to_worktree(
    target: &WorktreeCreateTarget<'_>,
    project_wt_dir: &Path,
    worktree_id: WorktreeId,
    canonical_wt: &Path,
) -> Result<ResolvedWorktreeCreate, ApiError> {
    let staging_dir = project_wt_dir.join(format!(".convert-staging-{}", Uuid::new_v4().simple()));
    fs::rename(canonical_wt, &staging_dir).map_err(|source| {
        map_git_repo_error(&GitRepoError::PrepareDirectory {
            path: canonical_wt.to_path_buf(),
            source,
        })
    })?;

    let created = match create_fresh_worktree(
        target.data_dir,
        target.backend,
        &target.project.id,
        &worktree_id,
        target.branch,
        target.repo_paths,
    ) {
        Ok(created) => created,
        Err(err) => {
            restore_staging_dir_best_effort(&staging_dir, canonical_wt);
            return Err(err);
        }
    };

    let skip_dot_repo = matches!(target.backend, ProjectWorktreeBackend::RepoManifest(_));
    let protected_repo_git_paths = if skip_dot_repo {
        collect_fresh_repo_git_paths(&created.path)
    } else {
        HashSet::new()
    };
    if let Err(err) = copy_staged_entries_preserving_files(
        &staging_dir,
        &staging_dir,
        &created.path,
        skip_dot_repo,
        &protected_repo_git_paths,
    ) {
        warn!(
            staging = %staging_dir.display(),
            target = %created.path.display(),
            %err,
            "failed to copy preserved files into converted worktree; rolling back"
        );
        rollback_partial_converted_worktree(
            target,
            &worktree_id,
            &created.path,
            created.branch_created,
            &staging_dir,
            canonical_wt,
        );
        return Err(map_git_repo_error(&GitRepoError::PrepareDirectory {
            path: created.path,
            source: err,
        }));
    }

    Ok(ResolvedWorktreeCreate {
        worktree_id,
        path: created.path,
        branch: target.branch.to_owned(),
        branch_created: created.branch_created,
        moved_aside_path: None,
        convert_staging_dir: Some(staging_dir),
    })
}

fn collect_fresh_repo_git_paths(worktree_root: &Path) -> HashSet<PathBuf> {
    let Some(meta) = repo_worktrees::read_repo_worktree_metadata(worktree_root) else {
        return HashSet::new();
    };
    meta.materialized_repos
        .into_iter()
        .map(|rel_path| worktree_root.join(rel_path).join(".git"))
        .collect()
}

fn rollback_partial_converted_worktree(
    target: &WorktreeCreateTarget<'_>,
    worktree_id: &WorktreeId,
    created_path: &Path,
    branch_created: bool,
    staging_dir: &Path,
    original_path: &Path,
) {
    let removed = match git_repos::remove_backend_worktree(
        target.data_dir,
        target.backend,
        &target.project.id,
        worktree_id,
        created_path,
        true,
    ) {
        Ok(()) => true,
        Err(err) => {
            warn!(
                path = %created_path.display(),
                %err,
                "failed to remove partial converted worktree during rollback"
            );
            matches!(fs::symlink_metadata(created_path), Err(meta_err) if meta_err.kind() == io::ErrorKind::NotFound)
        }
    };
    if branch_created
        && let ProjectWorktreeBackend::SingleGit(bare_repo) = target.backend
        && let Err(err) = git_repos::delete_branch(bare_repo, target.branch)
    {
        warn!(
            branch = target.branch,
            %err,
            "failed to delete newly created branch during convert rollback"
        );
    }
    if removed {
        restore_staging_dir_best_effort(staging_dir, original_path);
    } else {
        warn!(
            staging = %staging_dir.display(),
            target = %original_path.display(),
            "keeping staging folder intact because partial worktree could not be removed"
        );
    }
}

fn restore_staging_dir_best_effort(staging_dir: &Path, original_path: &Path) {
    if let Err(restore_err) = fs::rename(staging_dir, original_path) {
        warn!(
            staging = %staging_dir.display(),
            target = %original_path.display(),
            %restore_err,
            "failed to restore staging folder after worktree convert failure"
        );
    }
}

fn copy_staged_entries_preserving_files(
    staging_root: &Path,
    src_dir: &Path,
    dst_dir: &Path,
    skip_dot_repo: bool,
    protected_repo_git_paths: &HashSet<PathBuf>,
) -> io::Result<()> {
    for entry_res in fs::read_dir(src_dir)? {
        let entry = entry_res?;
        let name = entry.file_name();
        if src_dir == staging_root && (name == ".git" || (skip_dot_repo && name == ".repo")) {
            continue;
        }
        let src_path = src_dir.join(&name);
        let dst_path = dst_dir.join(&name);
        if protected_repo_git_paths.contains(&dst_path) {
            continue;
        }
        let meta = fs::symlink_metadata(&src_path)?;
        if meta.file_type().is_symlink() {
            let link_target = fs::read_link(&src_path)?;
            if fs::symlink_metadata(&dst_path).is_ok() {
                remove_existing_destination(&dst_path)?;
            }
            std::os::unix::fs::symlink(&link_target, &dst_path)?;
        } else if meta.is_dir() {
            match fs::symlink_metadata(&dst_path) {
                Ok(dst_meta) if !dst_meta.file_type().is_symlink() && dst_meta.is_dir() => {}
                Ok(_) => {
                    remove_existing_destination(&dst_path)?;
                    fs::create_dir(&dst_path)?;
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    fs::create_dir(&dst_path)?;
                }
                Err(err) => return Err(err),
            }
            copy_staged_entries_preserving_files(
                staging_root,
                &src_path,
                &dst_path,
                skip_dot_repo,
                protected_repo_git_paths,
            )?;
        } else {
            if fs::symlink_metadata(&dst_path).is_ok() {
                remove_existing_destination(&dst_path)?;
            }
            if fs::copy(&src_path, &dst_path)? == 0 && meta.len() > 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "incomplete file copy during worktree convert",
                ));
            }
        }
    }
    Ok(())
}

fn remove_existing_destination(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}
