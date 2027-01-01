// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use beamshift_confined_fs::{ConfinedDir, ConfinedPathError};

use crate::git_hardening::find_enclosing_repo_storage_dir;

use super::diff::DiffInspectError;
use super::git_config_safety::verify_git_dir_internals;

const MAX_AGENTS_MD_BYTES: usize = 64 * 1024;
const MAX_GIT_POINTER_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceGitState {
    NotAGitRepo,
    GitRepo,
}

pub(crate) struct ConfinedDirEntry {
    pub(crate) rel_path: String,
    pub(crate) dir: ConfinedDir,
}

pub(crate) struct ResolvedConfinedGitRepo {
    pub(crate) git_root_dir: ConfinedDir,
    pub(crate) git_root_rel_to_workspace: String,
    pub(crate) scope_rel_to_git_root: String,
}

impl ResolvedConfinedGitRepo {
    #[must_use]
    pub(crate) fn pathspec(&self) -> &str {
        if self.scope_rel_to_git_root.is_empty() {
            "."
        } else {
            self.scope_rel_to_git_root.as_str()
        }
    }
}

struct LinkedWorktreeRoot {
    git_dir: ConfinedDir,
    common_dir: ConfinedDir,
}

pub(crate) fn open_confined_workspace_chain(
    workspace_root: &Path,
    normalized_subdir: &str,
) -> Result<Vec<ConfinedDirEntry>, DiffInspectError> {
    let root_dir = ConfinedDir::open_nofollow(workspace_root).map_err(|source| {
        DiffInspectError::WorkspaceSubdirUnavailable {
            path: workspace_root.to_path_buf(),
            source,
        }
    })?;
    let mut chain = vec![ConfinedDirEntry {
        rel_path: String::new(),
        dir: root_dir,
    }];
    let mut rel_acc = String::new();
    for segment in normalized_subdir.split('/').filter(|seg| !seg.is_empty()) {
        let Some(parent) = chain.last() else {
            break;
        };
        let next_path = parent.dir.as_path().join(segment);
        let next_dir = parent
            .dir
            .open_subdir_nofollow(OsStr::new(segment))
            .map_err(|source| DiffInspectError::WorkspaceSubdirUnavailable {
                path: next_path,
                source,
            })?;
        if !rel_acc.is_empty() {
            rel_acc.push('/');
        }
        rel_acc.push_str(segment);
        chain.push(ConfinedDirEntry {
            rel_path: rel_acc.clone(),
            dir: next_dir,
        });
    }
    Ok(chain)
}

pub(crate) fn open_confined_existing_prefix_chain(
    workspace_root: &Path,
    normalized_confined_subdir: &str,
    normalized_extra_path: &str,
) -> Result<Vec<ConfinedDirEntry>, DiffInspectError> {
    let mut chain = open_confined_workspace_chain(workspace_root, normalized_confined_subdir)?;
    let mut rel_acc = normalized_confined_subdir.to_owned();
    for segment in normalized_extra_path
        .split('/')
        .filter(|seg| !seg.is_empty())
    {
        let Some(parent) = chain.last() else {
            break;
        };
        let next_path = parent.dir.as_path().join(segment);
        match parent.dir.open_subdir_nofollow(OsStr::new(segment)) {
            Ok(next_dir) => {
                if !rel_acc.is_empty() {
                    rel_acc.push('/');
                }
                rel_acc.push_str(segment);
                chain.push(ConfinedDirEntry {
                    rel_path: rel_acc.clone(),
                    dir: next_dir,
                });
            }
            Err(ConfinedPathError::NotFound | ConfinedPathError::NotDirectory(_)) => break,
            Err(source) => {
                return Err(DiffInspectError::WorkspaceSubdirUnavailable {
                    path: next_path,
                    source,
                });
            }
        }
    }
    Ok(chain)
}

pub(crate) fn resolve_confined_git_repo(
    chain: Vec<ConfinedDirEntry>,
    target_rel_path: &str,
) -> Result<Option<ResolvedConfinedGitRepo>, DiffInspectError> {
    let Some(root_entry) = chain.first() else {
        return Ok(None);
    };
    let confinement_root = root_entry.dir.as_path().to_path_buf();
    let root_linked_wt = detect_root_linked_worktree(&root_entry.dir);

    for entry in chain.into_iter().rev() {
        let state = verify_workspace_git_entry_confined(
            &confinement_root,
            root_linked_wt.as_ref(),
            &entry.dir,
        )?;
        if state == WorkspaceGitState::GitRepo {
            let scope_rel_to_git_root =
                compute_scope_rel_to_git_root(&entry.rel_path, target_rel_path);
            return Ok(Some(ResolvedConfinedGitRepo {
                git_root_dir: entry.dir,
                git_root_rel_to_workspace: entry.rel_path,
                scope_rel_to_git_root,
            }));
        }
    }
    Ok(None)
}

fn compute_scope_rel_to_git_root(git_root_rel: &str, target_rel: &str) -> String {
    if git_root_rel.is_empty() {
        return target_rel.to_owned();
    }
    if target_rel == git_root_rel {
        return String::new();
    }
    target_rel
        .strip_prefix(git_root_rel)
        .and_then(|rest| rest.strip_prefix('/'))
        .map_or_else(String::new, str::to_owned)
}

fn verify_workspace_git_entry_confined(
    confinement_root: &Path,
    root_linked_wt: Option<&LinkedWorktreeRoot>,
    candidate_dir: &ConfinedDir,
) -> Result<WorkspaceGitState, DiffInspectError> {
    let candidate_path = candidate_dir.as_path();
    let dot_git_path = candidate_path.join(".git");
    let repo_storage_root = open_repo_storage_root(confinement_root);
    match candidate_dir.open_subdir_nofollow(OsStr::new(".git")) {
        Ok(git_dir) => {
            verify_git_dir_internals(
                &git_dir,
                Some(candidate_path),
                confinement_root,
                repo_storage_root.as_deref(),
            )?;
            if let Some(common_dir) =
                verify_optional_confined_commondir(&git_dir, confinement_root)?
            {
                verify_git_dir_internals(
                    &common_dir,
                    None,
                    confinement_root,
                    repo_storage_root.as_deref(),
                )?;
            }
            Ok(WorkspaceGitState::GitRepo)
        }
        Err(ConfinedPathError::NotFound) => Ok(WorkspaceGitState::NotAGitRepo),
        Err(ConfinedPathError::Symlink) => {
            let Some(repo_root) = repo_storage_root.as_deref() else {
                return Err(DiffInspectError::UnsafeGitConfig { path: dot_git_path });
            };
            let git_dir =
                open_confined_symlink_git_dir(&dot_git_path, confinement_root, repo_root)?;
            verify_git_dir_internals(
                &git_dir,
                Some(candidate_path),
                confinement_root,
                Some(repo_root),
            )?;
            if let Some(common_dir) =
                verify_optional_confined_commondir(&git_dir, confinement_root)?
            {
                verify_git_dir_internals(&common_dir, None, confinement_root, Some(repo_root))?;
            }
            Ok(WorkspaceGitState::GitRepo)
        }
        Err(ConfinedPathError::NotDirectory(_)) => {
            verify_confined_gitfile(
                confinement_root,
                repo_storage_root.as_deref(),
                root_linked_wt,
                candidate_dir,
                &dot_git_path,
            )?;
            Ok(WorkspaceGitState::GitRepo)
        }
        Err(_) => Err(DiffInspectError::UnsafeGitConfig { path: dot_git_path }),
    }
}

fn open_repo_storage_root(confinement_root: &Path) -> Option<PathBuf> {
    let dot_repo = confinement_root.join(".repo");
    ConfinedDir::open_nofollow(&dot_repo)
        .ok()
        .map(|dir| dir.as_path().to_path_buf())
}

fn open_confined_symlink_git_dir(
    dot_git_path: &Path,
    confinement_root: &Path,
    repo_root: &Path,
) -> Result<ConfinedDir, DiffInspectError> {
    let canonical =
        fs::canonicalize(dot_git_path).map_err(|_| DiffInspectError::UnsafeGitConfig {
            path: dot_git_path.to_path_buf(),
        })?;
    if !canonical.starts_with(confinement_root) || !canonical.starts_with(repo_root) {
        return Err(DiffInspectError::UnsafeGitConfig {
            path: dot_git_path.to_path_buf(),
        });
    }
    let git_dir =
        ConfinedDir::open_nofollow(&canonical).map_err(|_| DiffInspectError::UnsafeGitConfig {
            path: dot_git_path.to_path_buf(),
        })?;
    if !git_dir.as_path().starts_with(confinement_root) || !git_dir.as_path().starts_with(repo_root)
    {
        return Err(DiffInspectError::UnsafeGitConfig {
            path: dot_git_path.to_path_buf(),
        });
    }
    Ok(git_dir)
}

pub(crate) fn read_confined_agents_md(
    dir: &ConfinedDir,
) -> Result<Option<String>, DiffInspectError> {
    let path = dir.as_path().join("AGENTS.md");
    let Some(file) = dir
        .open_regular_file_nofollow(OsStr::new("AGENTS.md"))
        .map_err(|source| DiffInspectError::ReadAgentsMd {
            path: path.clone(),
            source,
        })?
    else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    let max_read = u64::try_from(MAX_AGENTS_MD_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let read_len = file
        .take(max_read)
        .read_to_end(&mut bytes)
        .map_err(|source| DiffInspectError::ReadAgentsMd { path, source })?;
    let truncated = read_len > MAX_AGENTS_MD_BYTES;
    if truncated {
        bytes.truncate(MAX_AGENTS_MD_BYTES);
    }
    let content = decode_bounded_text(&bytes, truncated);
    Ok((!content.is_empty()).then_some(content))
}

#[must_use]
pub(crate) fn decode_bounded_text(bytes: &[u8], truncated: bool) -> String {
    let text = String::from_utf8_lossy(bytes);
    if truncated && let Some((complete, _)) = text.rsplit_once('\n') {
        return complete.trim_end().to_owned();
    }
    text.trim_end().to_owned()
}

fn detect_root_linked_worktree(root_dir: &ConfinedDir) -> Option<LinkedWorktreeRoot> {
    let dot_git_path = root_dir.as_path().join(".git");
    if !matches!(
        root_dir.open_subdir_nofollow(OsStr::new(".git")),
        Err(ConfinedPathError::NotDirectory(_))
    ) {
        return None;
    }
    let raw_target = read_gitfile_target(root_dir, &dot_git_path).ok()?;
    let candidate = resolve_relative_path(root_dir.as_path(), Path::new(&raw_target));
    let git_dir = ConfinedDir::open_nofollow(&candidate).ok()?;
    if git_dir.as_path().starts_with(root_dir.as_path()) {
        return None;
    }
    let common_dir = open_verified_linked_worktree_common_dir(&git_dir, root_dir.as_path())?;
    Some(LinkedWorktreeRoot {
        git_dir,
        common_dir,
    })
}

fn read_gitfile_target(dir: &ConfinedDir, dot_git_path: &Path) -> Result<String, DiffInspectError> {
    let raw_pointer = read_required_pointer_file(dir, OsStr::new(".git"), dot_git_path)?;
    raw_pointer
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|value| !value.is_empty() && !value.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(|| DiffInspectError::UnsafeGitConfig {
            path: dot_git_path.to_path_buf(),
        })
}

fn verify_confined_gitfile(
    confinement_root: &Path,
    repo_storage_root: Option<&Path>,
    root_linked_wt: Option<&LinkedWorktreeRoot>,
    candidate_dir: &ConfinedDir,
    dot_git_path: &Path,
) -> Result<(), DiffInspectError> {
    let candidate_path = candidate_dir.as_path();
    let raw_target = read_gitfile_target(candidate_dir, dot_git_path)?;
    let candidate = resolve_relative_path(candidate_path, Path::new(&raw_target));
    let git_dir =
        ConfinedDir::open_nofollow(&candidate).map_err(|_| DiffInspectError::UnsafeGitConfig {
            path: dot_git_path.to_path_buf(),
        })?;
    if git_dir.as_path().starts_with(confinement_root) {
        verify_git_dir_internals(
            &git_dir,
            Some(candidate_path),
            confinement_root,
            repo_storage_root,
        )?;
        if let Some(common_dir) = verify_optional_confined_commondir(&git_dir, confinement_root)? {
            verify_git_dir_internals(&common_dir, None, confinement_root, repo_storage_root)?;
        }
        return Ok(());
    }
    if let Some(common_dir) = open_verified_linked_worktree_common_dir(&git_dir, candidate_path) {
        let common_repo_root = find_enclosing_repo_storage_dir(common_dir.as_path());
        verify_git_dir_internals(
            &git_dir,
            Some(candidate_path),
            confinement_root,
            common_repo_root.as_deref(),
        )?;
        verify_git_dir_internals(
            &common_dir,
            None,
            confinement_root,
            common_repo_root.as_deref(),
        )?;
        return Ok(());
    }
    if let Some(wt_root) = root_linked_wt {
        let wt_modules = wt_root.git_dir.as_path().join("modules");
        let common_modules = wt_root.common_dir.as_path().join("modules");
        let in_wt_modules = git_dir.as_path().starts_with(&wt_modules);
        let in_common_modules = git_dir.as_path().starts_with(&common_modules);
        if in_wt_modules || in_common_modules {
            let module_root = if in_wt_modules {
                wt_root.git_dir.as_path()
            } else {
                wt_root.common_dir.as_path()
            };
            verify_git_dir_internals(&git_dir, Some(candidate_path), confinement_root, None)?;
            if let Some(common_dir) = verify_optional_confined_commondir(&git_dir, module_root)? {
                verify_git_dir_internals(&common_dir, None, confinement_root, None)?;
            }
            return Ok(());
        }
    }
    Err(DiffInspectError::UnsafeGitConfig {
        path: dot_git_path.to_path_buf(),
    })
}

fn verify_optional_confined_commondir(
    git_dir: &ConfinedDir,
    allowed_root: &Path,
) -> Result<Option<ConfinedDir>, DiffInspectError> {
    let commondir_path = git_dir.as_path().join("commondir");
    match git_dir.verify_regular_file_nofollow(OsStr::new("commondir")) {
        Err(ConfinedPathError::NotFound) => return Ok(None),
        Ok(()) => {}
        Err(_) => {
            return Err(DiffInspectError::UnsafeGitConfig {
                path: commondir_path,
            });
        }
    }
    let raw_common = read_required_pointer_file(git_dir, OsStr::new("commondir"), &commondir_path)?;
    let trimmed = raw_common.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(DiffInspectError::UnsafeGitConfig {
            path: commondir_path,
        });
    }
    let candidate = resolve_relative_path(git_dir.as_path(), Path::new(trimmed));
    let common_dir =
        ConfinedDir::open_nofollow(&candidate).map_err(|_| DiffInspectError::UnsafeGitConfig {
            path: commondir_path.clone(),
        })?;
    if !common_dir.as_path().starts_with(allowed_root) {
        return Err(DiffInspectError::UnsafeGitConfig {
            path: commondir_path,
        });
    }
    Ok(Some(common_dir))
}

fn open_verified_linked_worktree_common_dir(
    git_dir: &ConfinedDir,
    expected_worktree_root: &Path,
) -> Option<ConfinedDir> {
    let git_dir_path = git_dir.as_path();
    let worktrees_dir = git_dir_path.parent()?;
    if worktrees_dir.file_name() != Some(OsStr::new("worktrees")) {
        return None;
    }
    let expected_common = worktrees_dir.parent()?;
    let back_ptr_path = git_dir_path.join("gitdir");
    let raw_back_ptr =
        read_required_pointer_file(git_dir, OsStr::new("gitdir"), &back_ptr_path).ok()?;
    let trimmed_back_ptr = raw_back_ptr.trim();
    if trimmed_back_ptr.is_empty() || trimmed_back_ptr.chars().any(char::is_control) {
        return None;
    }
    let back_ptr = Path::new(trimmed_back_ptr);
    if back_ptr.file_name() != Some(OsStr::new(".git")) {
        return None;
    }
    let back_parent = back_ptr.parent()?;
    let opened_parent = ConfinedDir::open_nofollow(back_parent).ok()?;
    if opened_parent.as_path() != expected_worktree_root {
        return None;
    }
    let commondir_path = git_dir_path.join("commondir");
    let raw_common =
        read_required_pointer_file(git_dir, OsStr::new("commondir"), &commondir_path).ok()?;
    let trimmed_common = raw_common.trim();
    if trimmed_common.is_empty() || trimmed_common.chars().any(char::is_control) {
        return None;
    }
    let common_candidate = resolve_relative_path(git_dir_path, Path::new(trimmed_common));
    let opened_common = ConfinedDir::open_nofollow(&common_candidate).ok()?;
    (opened_common.as_path() == expected_common).then_some(opened_common)
}

fn read_required_pointer_file(
    dir: &ConfinedDir,
    name: &OsStr,
    error_path: &Path,
) -> Result<String, DiffInspectError> {
    dir.verify_regular_file_nofollow(name)
        .map_err(|_| DiffInspectError::UnsafeGitConfig {
            path: error_path.to_path_buf(),
        })?;
    let Some(file) =
        dir.open_regular_file_nofollow(name)
            .map_err(|_| DiffInspectError::UnsafeGitConfig {
                path: error_path.to_path_buf(),
            })?
    else {
        return Err(DiffInspectError::UnsafeGitConfig {
            path: error_path.to_path_buf(),
        });
    };
    let mut bytes = Vec::new();
    let max_read = u64::try_from(MAX_GIT_POINTER_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let read_len = file.take(max_read).read_to_end(&mut bytes).map_err(|_| {
        DiffInspectError::UnsafeGitConfig {
            path: error_path.to_path_buf(),
        }
    })?;
    if read_len > MAX_GIT_POINTER_BYTES {
        return Err(DiffInspectError::UnsafeGitConfig {
            path: error_path.to_path_buf(),
        });
    }
    String::from_utf8(bytes).map_err(|_| DiffInspectError::UnsafeGitConfig {
        path: error_path.to_path_buf(),
    })
}

fn resolve_relative_path(base: &Path, candidate: &Path) -> PathBuf {
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        base.join(candidate)
    }
}
