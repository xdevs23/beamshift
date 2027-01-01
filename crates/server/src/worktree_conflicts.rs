// SPDX-License-Identifier: AGPL-3.0-only

mod convert;
mod replace;

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use beamshift_confined_fs::{ConfinedRoot, resolve_or_keep};
use beamshift_contracts::{PathConflictActionWire, PathConflictDetails, PathConflictKindWire};
use beamshift_core::project::{Project, ProjectId, ProjectStore};
use beamshift_core::terminal::TabMeta;
use beamshift_core::worktree::{ProjectWorktree, WorktreeId, WorktreeStore};
use beamshift_store::SqliteStore;
use sha2::{Digest, Sha256};

use self::convert::convert_existing_dir_to_worktree;
use self::replace::{delete_and_create_worktree, move_aside_and_create_worktree};

use crate::api::ApiError;
use crate::git_repos::{self, CreatedWorktree, GitRepoError, ProjectWorktreeBackend};
use crate::scratch::dir_has_entries;
use crate::workspace_vcs::repo_worktrees;
use crate::worktrees_api::{map_git_repo_error, worktree_has_active_session};

const MAX_SLUG_LEN: usize = 24;

#[derive(Debug)]
pub(crate) struct ResolvedWorktreeCreate {
    pub(crate) worktree_id: WorktreeId,
    pub(crate) path: PathBuf,
    pub(crate) branch: String,
    pub(crate) branch_created: bool,
    pub(crate) moved_aside_path: Option<String>,
    pub(crate) convert_staging_dir: Option<PathBuf>,
}

pub(crate) struct WorktreeCreateTarget<'a> {
    pub(crate) data_dir: &'a Path,
    pub(crate) store: &'a SqliteStore,
    pub(crate) project: &'a Project,
    pub(crate) backend: &'a ProjectWorktreeBackend,
    pub(crate) branch: &'a str,
    pub(crate) id_key: &'a str,
    pub(crate) repo_paths: &'a [String],
    pub(crate) on_conflict: Option<PathConflictActionWire>,
    pub(crate) force: bool,
    pub(crate) live_tabs: &'a [TabMeta],
    pub(crate) active_coding_worktrees: &'a HashSet<WorktreeId>,
}

#[must_use]
pub(crate) fn deterministic_worktree_id(project_id: &ProjectId, key: &str) -> WorktreeId {
    deterministic_worktree_id_with_salt(project_id, key, None)
}

fn deterministic_worktree_id_with_salt(
    project_id: &ProjectId,
    key: &str,
    salt: Option<u32>,
) -> WorktreeId {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in key.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            slug.push(lower);
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
        if slug.len() >= MAX_SLUG_LEN {
            break;
        }
    }
    let trimmed_slug = slug.trim_matches('-');
    let slug_part = if trimmed_slug.is_empty() {
        "wt"
    } else {
        trimmed_slug
    };

    let mut hasher = Sha256::new();
    hasher.update(project_id.as_str().as_bytes());
    hasher.update([0_u8]);
    hasher.update(key.as_bytes());
    if let Some(nonce) = salt {
        hasher.update([0_u8]);
        hasher.update(nonce.to_be_bytes());
    }
    let digest = hasher.finalize();
    let hex_suffix = format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    );
    WorktreeId::new(format!("wt-{slug_part}-{hex_suffix}"))
}

pub(crate) fn resolve_non_colliding_worktree_id(
    project_id: &ProjectId,
    id_key: &str,
    tracked_worktrees: &[ProjectWorktree],
) -> WorktreeId {
    let base = deterministic_worktree_id(project_id, id_key);
    if !tracked_worktrees.iter().any(|wt| wt.id == base) {
        return base;
    }
    for salt in 1_u32.. {
        let candidate = deterministic_worktree_id_with_salt(project_id, id_key, Some(salt));
        if !tracked_worktrees.iter().any(|wt| wt.id == candidate) {
            return candidate;
        }
    }
    base
}

pub(crate) fn prepare_or_create_worktree(
    target: &WorktreeCreateTarget<'_>,
) -> Result<ResolvedWorktreeCreate, ApiError> {
    let project_wt_dir =
        git_repos::prepare_project_worktrees_dir(target.data_dir, &target.project.id)
            .map_err(|err| map_git_repo_error(&err))?;

    let tracked_worktrees = target
        .store
        .list_worktrees(&target.project.id)
        .map_err(ApiError::from_store)?;
    if tracked_worktrees
        .iter()
        .any(|wt| wt.branch.as_deref() == Some(target.branch))
    {
        return Err(ApiError::conflict(
            "branch_already_checked_out",
            format!(
                "A tracked worktree already exists for branch '{}'.",
                target.branch
            ),
        ));
    }

    let candidate_id =
        resolve_non_colliding_worktree_id(&target.project.id, target.id_key, &tracked_worktrees);
    let candidate_path = project_wt_dir.join(candidate_id.as_str());
    let (worktree_id, wt_path) = match fs::symlink_metadata(&candidate_path) {
        Ok(_) => (candidate_id, candidate_path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let ProjectWorktreeBackend::SingleGit(bare_repo) = target.backend
                && let Some((legacy_id, legacy_path)) =
                    git_repos::find_checked_out_worktree_in_project_dir(
                        target.data_dir,
                        bare_repo,
                        &target.project.id,
                        target.branch,
                    )
                    .map_err(|err| map_git_repo_error(&err))?
                && !tracked_worktrees.iter().any(|wt| wt.id == legacy_id)
            {
                (legacy_id, legacy_path)
            } else {
                let created = create_fresh_worktree(
                    target.data_dir,
                    target.backend,
                    &target.project.id,
                    &candidate_id,
                    target.branch,
                    target.repo_paths,
                )?;
                return Ok(ResolvedWorktreeCreate {
                    worktree_id: candidate_id,
                    path: created.path,
                    branch: target.branch.to_owned(),
                    branch_created: created.branch_created,
                    moved_aside_path: None,
                    convert_staging_dir: None,
                });
            }
        }
        Err(source) => {
            return Err(map_git_repo_error(&GitRepoError::PrepareDirectory {
                path: candidate_path,
                source,
            }));
        }
    };

    resolve_existing_worktree_conflict(target, &project_wt_dir, worktree_id, &wt_path)
}

fn resolve_existing_worktree_conflict(
    target: &WorktreeCreateTarget<'_>,
    project_wt_dir: &Path,
    worktree_id: WorktreeId,
    wt_path: &Path,
) -> Result<ResolvedWorktreeCreate, ApiError> {
    let canonical_wt = verify_confined_conflict_dir(project_wt_dir, &worktree_id, wt_path)?;
    ensure_conflict_dir_not_project_root(target, &canonical_wt)?;
    let details = classify_existing_worktree_dir(target.backend, &worktree_id, &canonical_wt)?;

    let Some(action) = target.on_conflict else {
        return Err(ApiError::path_already_exists(
            "A folder already exists at the target worktree path.",
            details,
        ));
    };
    if action == PathConflictActionWire::Unknown {
        return Err(ApiError::bad_request(
            "invalid_conflict_action",
            "Unsupported conflict resolution action.",
        ));
    }
    if !details.allowed_actions.contains(&action) {
        return Err(ApiError::path_conflict_action_not_allowed(
            "The requested conflict resolution action is not valid for this folder.",
            details,
        ));
    }

    match action {
        PathConflictActionWire::Reuse => {
            reuse_existing_worktree(target.backend, worktree_id, &canonical_wt, target.branch)
        }
        PathConflictActionWire::Convert => {
            ensure_conflict_dir_idle(target, &worktree_id, &canonical_wt)?;
            convert_existing_dir_to_worktree(target, project_wt_dir, worktree_id, &canonical_wt)
        }
        PathConflictActionWire::MoveAside => {
            ensure_conflict_dir_idle(target, &worktree_id, &canonical_wt)?;
            move_aside_and_create_worktree(target, project_wt_dir, &worktree_id, &canonical_wt)
        }
        PathConflictActionWire::Delete => {
            ensure_conflict_dir_idle(target, &worktree_id, &canonical_wt)?;
            delete_and_create_worktree(target, &details, &worktree_id, &canonical_wt)
        }
        PathConflictActionWire::Unknown => Err(ApiError::bad_request(
            "invalid_conflict_action",
            "Unsupported conflict resolution action.",
        )),
    }
}

fn ensure_conflict_dir_not_project_root(
    target: &WorktreeCreateTarget<'_>,
    canonical_wt: &Path,
) -> Result<(), ApiError> {
    let project_roots: Vec<PathBuf> = target
        .store
        .list_projects()
        .map_err(ApiError::from_store)?
        .into_iter()
        .map(|project| PathBuf::from(project.root_path))
        .collect();
    if git_repos::path_overlaps_any(canonical_wt, &project_roots) {
        return Err(ApiError::conflict(
            "path_in_use_by_project",
            "This folder is currently used by a registered project.",
        ));
    }
    Ok(())
}

fn verify_confined_conflict_dir(
    project_wt_dir: &Path,
    worktree_id: &WorktreeId,
    wt_path: &Path,
) -> Result<PathBuf, ApiError> {
    let meta = fs::symlink_metadata(wt_path).map_err(|_| {
        map_git_repo_error(&GitRepoError::UntrustedWorktreePath {
            path: wt_path.to_path_buf(),
        })
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(map_git_repo_error(&GitRepoError::UntrustedWorktreePath {
            path: wt_path.to_path_buf(),
        }));
    }
    let project_root = ConfinedRoot::open_nofollow(project_wt_dir).map_err(|_| {
        map_git_repo_error(&GitRepoError::UntrustedWorktreePath {
            path: wt_path.to_path_buf(),
        })
    })?;
    let expected = project_root.as_path().join(worktree_id.as_str());
    let resolved = project_root
        .resolve_dir_nofollow(Path::new(worktree_id.as_str()))
        .map_err(|_| {
            map_git_repo_error(&GitRepoError::UntrustedWorktreePath {
                path: wt_path.to_path_buf(),
            })
        })?;
    if resolved != expected {
        return Err(map_git_repo_error(&GitRepoError::UntrustedWorktreePath {
            path: resolved,
        }));
    }
    Ok(resolved)
}

fn classify_existing_worktree_dir(
    backend: &ProjectWorktreeBackend,
    worktree_id: &WorktreeId,
    canonical_wt: &Path,
) -> Result<PathConflictDetails, ApiError> {
    let existing_path =
        git_repos::path_to_utf8(canonical_wt).map_err(|err| map_git_repo_error(&err))?;
    let is_empty = !dir_has_entries(canonical_wt).map_err(|source| {
        map_git_repo_error(&GitRepoError::PrepareDirectory {
            path: canonical_wt.to_path_buf(),
            source,
        })
    })?;
    if is_empty {
        return Ok(PathConflictDetails {
            existing_path,
            kind: PathConflictKindWire::EmptyDirectory,
            allowed_actions: vec![
                PathConflictActionWire::Convert,
                PathConflictActionWire::MoveAside,
                PathConflictActionWire::Delete,
            ],
            hint: Some(String::from(
                "An empty folder already exists at this worktree location.",
            )),
            is_dirty: false,
        });
    }

    let is_matching_managed = match backend {
        ProjectWorktreeBackend::SingleGit(bare_repo) => {
            git_repos::is_linked_worktree_of_repo(bare_repo, worktree_id, canonical_wt)
        }
        ProjectWorktreeBackend::RepoManifest(repo_root) => {
            fs::canonicalize(repo_root).is_ok_and(|canon_root| {
                repo_worktrees::read_repo_worktree_metadata(canonical_wt).is_some_and(|meta| {
                    fs::canonicalize(&meta.primary_root)
                        .is_ok_and(|meta_root| meta_root == canon_root)
                })
            })
        }
    };
    if is_matching_managed {
        let is_dirty =
            git_repos::inspect_backend_worktree(backend, worktree_id, canonical_wt).dirty;
        let hint = if is_dirty {
            "A kept worktree checkout with uncommitted changes already exists on disk."
        } else {
            "A kept worktree checkout for this project already exists on disk."
        };
        return Ok(PathConflictDetails {
            existing_path,
            kind: PathConflictKindWire::ManagedWorktree,
            allowed_actions: vec![
                PathConflictActionWire::Reuse,
                PathConflictActionWire::MoveAside,
                PathConflictActionWire::Delete,
            ],
            hint: Some(String::from(hint)),
            is_dirty,
        });
    }

    if matches!(backend, ProjectWorktreeBackend::RepoManifest(_))
        && fs::symlink_metadata(canonical_wt.join(".repo")).is_ok()
    {
        return Ok(PathConflictDetails {
            existing_path,
            kind: PathConflictKindWire::NonEmptyDirectory,
            allowed_actions: vec![
                PathConflictActionWire::MoveAside,
                PathConflictActionWire::Delete,
            ],
            hint: Some(String::from(
                "An existing .repo checkout occupies this folder.",
            )),
            is_dirty: false,
        });
    }

    if fs::symlink_metadata(canonical_wt.join(".git")).is_ok() {
        return Ok(PathConflictDetails {
            existing_path,
            kind: PathConflictKindWire::ExistingGitRepo,
            allowed_actions: vec![
                PathConflictActionWire::MoveAside,
                PathConflictActionWire::Delete,
            ],
            hint: Some(String::from(
                "An existing Git repository occupies this folder.",
            )),
            is_dirty: false,
        });
    }

    Ok(PathConflictDetails {
        existing_path,
        kind: PathConflictKindWire::NonEmptyDirectory,
        allowed_actions: vec![
            PathConflictActionWire::Convert,
            PathConflictActionWire::MoveAside,
            PathConflictActionWire::Delete,
        ],
        hint: Some(String::from(
            "A non-empty folder exists here. Convert preserves its files inside the new worktree.",
        )),
        is_dirty: false,
    })
}

fn ensure_conflict_dir_idle(
    target: &WorktreeCreateTarget<'_>,
    worktree_id: &WorktreeId,
    canonical_wt: &Path,
) -> Result<(), ApiError> {
    let wt_path_str =
        git_repos::path_to_utf8(canonical_wt).map_err(|err| map_git_repo_error(&err))?;
    if target.active_coding_worktrees.contains(worktree_id)
        || worktree_has_active_session(&wt_path_str, target.live_tabs, target.store)?
    {
        return Err(ApiError::conflict(
            "worktree_in_use",
            "Close active terminals and stop running VMs in this folder before replacing it.",
        ));
    }
    Ok(())
}

fn reuse_existing_worktree(
    backend: &ProjectWorktreeBackend,
    worktree_id: WorktreeId,
    canonical_wt: &Path,
    fallback_branch: &str,
) -> Result<ResolvedWorktreeCreate, ApiError> {
    let branch = match backend {
        ProjectWorktreeBackend::SingleGit(bare_repo) => {
            git_repos::repair_reused_worktree_linkage(bare_repo, &worktree_id, canonical_wt)
                .map_err(|err| map_git_repo_error(&err))?
                .unwrap_or_else(|| fallback_branch.to_owned())
        }
        ProjectWorktreeBackend::RepoManifest(_) => {
            repo_worktrees::read_repo_worktree_metadata(canonical_wt)
                .map_or_else(|| fallback_branch.to_owned(), |meta| meta.branch)
        }
    };
    Ok(ResolvedWorktreeCreate {
        worktree_id,
        path: resolve_or_keep(canonical_wt.to_path_buf()),
        branch,
        branch_created: false,
        moved_aside_path: None,
        convert_staging_dir: None,
    })
}

pub(super) fn create_fresh_worktree(
    data_dir: &Path,
    backend: &ProjectWorktreeBackend,
    project_id: &ProjectId,
    worktree_id: &WorktreeId,
    branch: &str,
    repo_paths: &[String],
) -> Result<CreatedWorktree, ApiError> {
    match backend {
        ProjectWorktreeBackend::SingleGit(bare_repo) => {
            git_repos::create_worktree(data_dir, bare_repo, project_id, worktree_id, branch)
        }
        ProjectWorktreeBackend::RepoManifest(repo_root) => repo_worktrees::create_repo_worktree(
            data_dir,
            repo_root,
            project_id,
            worktree_id,
            branch,
            repo_paths,
        ),
    }
    .map_err(|err| map_git_repo_error(&err))
}
