// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io;
use std::path::{Component, Path};

use beamshift_core::worktree::WorktreeId;
use tracing::warn;
use uuid::Uuid;

use super::{ResolvedWorktreeCreate, WorktreeCreateTarget, create_fresh_worktree};
use crate::api::ApiError;
use crate::git_repos::{GitRepoError, ProjectWorktreeBackend};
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
            if let Err(restore_err) = fs::rename(&staging_dir, canonical_wt) {
                warn!(
                    staging = %staging_dir.display(),
                    target = %canonical_wt.display(),
                    %restore_err,
                    "failed to restore staging folder after worktree convert failure"
                );
            }
            return Err(err);
        }
    };

    let skip_dot_repo = matches!(target.backend, ProjectWorktreeBackend::RepoManifest(_));
    if let Err(err) = merge_staged_entries_preserving_files(
        &staging_dir,
        &staging_dir,
        &created.path,
        skip_dot_repo,
    ) {
        warn!(
            staging = %staging_dir.display(),
            target = %created.path.display(),
            %err,
            "failed to restore preserved files into converted worktree"
        );
        return Err(map_git_repo_error(&GitRepoError::PrepareDirectory {
            path: created.path,
            source: err,
        }));
    }

    if let Err(err) = fs::remove_dir_all(&staging_dir) {
        warn!(
            staging = %staging_dir.display(),
            %err,
            "failed to remove empty conversion staging directory"
        );
    }

    Ok(ResolvedWorktreeCreate {
        worktree_id,
        path: created.path,
        branch: target.branch.to_owned(),
        branch_created: created.branch_created,
        moved_aside_path: None,
    })
}

fn merge_staged_entries_preserving_files(
    staging_root: &Path,
    src_dir: &Path,
    dst_dir: &Path,
    skip_dot_repo: bool,
) -> io::Result<()> {
    for entry_res in fs::read_dir(src_dir)? {
        let entry = entry_res?;
        let name = entry.file_name();
        if src_dir == staging_root && (name == ".git" || (skip_dot_repo && name == ".repo")) {
            continue;
        }
        let src_path = src_dir.join(&name);
        let dst_path = dst_dir.join(&name);
        let meta = fs::symlink_metadata(&src_path)?;
        if meta.file_type().is_symlink() {
            let link_target = fs::read_link(&src_path)?;
            if !relative_symlink_stays_inside(staging_root, &src_path, &link_target) {
                continue;
            }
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
            merge_staged_entries_preserving_files(
                staging_root,
                &src_path,
                &dst_path,
                skip_dot_repo,
            )?;
        } else {
            if fs::symlink_metadata(&dst_path).is_ok() {
                remove_existing_destination(&dst_path)?;
            }
            fs::rename(&src_path, &dst_path)?;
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

fn relative_symlink_stays_inside(root: &Path, link_path: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let Some(link_parent) = link_path.parent() else {
        return false;
    };
    let Ok(rel_parent) = link_parent.strip_prefix(root) else {
        return false;
    };
    let mut depth: usize = 0;
    for component in rel_parent.components().chain(target.components()) {
        match component {
            Component::CurDir => {}
            Component::Normal(_) => depth = depth.saturating_add(1),
            Component::ParentDir => {
                let Some(next) = depth.checked_sub(1) else {
                    return false;
                };
                depth = next;
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    true
}
