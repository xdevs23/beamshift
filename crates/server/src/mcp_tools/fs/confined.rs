// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};
use std::io;
use std::time::{Duration, Instant};

use beamshift_confined_fs::{
    ConfinedDir, ConfinedDirEntry, ConfinedEntryKind, ConfinedListStop, ConfinedPathError,
};

use crate::mcp_tools::workspace_scope::{CallerWorkspaceScope, join_rel_paths};

use super::error::FsToolError;
use super::gitignore::GitignoreStack;

pub(super) const FS_TOOL_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) const MAX_TRAVERSAL_DEPTH: usize = 64;
pub(super) const MAX_VISITED_ENTRIES: usize = 100_000;

#[derive(Clone, Copy)]
pub(super) struct WalkFilter {
    pub(super) include_hidden: bool,
    pub(super) respect_gitignore: bool,
}

#[derive(Default)]
pub(super) struct WalkStats {
    pub(super) pruned_by_depth_cap: bool,
    pub(super) skipped_unreadable: usize,
    pub(super) skipped_non_utf8: usize,
    pub(super) gitignore_warnings: usize,
}

impl WalkStats {
    pub(super) const fn record_depth_cap(&mut self) {
        self.pruned_by_depth_cap = true;
    }

    pub(super) const fn record_unreadable(&mut self) {
        self.skipped_unreadable = self.skipped_unreadable.saturating_add(1);
    }

    pub(super) const fn record_non_utf8(&mut self) {
        self.skipped_non_utf8 = self.skipped_non_utf8.saturating_add(1);
    }

    pub(super) const fn record_gitignore_warning(&mut self) {
        self.gitignore_warnings = self.gitignore_warnings.saturating_add(1);
    }
}

pub(super) struct ResolvedDirTarget {
    pub(super) dir: ConfinedDir,
    pub(super) scope_rel: String,
    pub(super) workspace_rel: String,
    pub(super) gitignore: GitignoreStack,
}

pub(super) enum ResolvedFsTarget {
    Dir(ResolvedDirTarget),
    File {
        parent_dir: ConfinedDir,
        file_name: OsString,
        rel_path: String,
        size_bytes: u64,
    },
}

pub(super) struct DirFrame {
    pub(super) dir: ConfinedDir,
    pub(super) entries: Vec<ConfinedDirEntry>,
    pub(super) scope_rel: String,
    pub(super) target_rel: String,
    pub(super) workspace_rel: String,
    pub(super) depth: usize,
    pub(super) pushed_gitignore: bool,
}

pub(super) struct ChildDirSpec<'a> {
    pub(super) name: &'a OsStr,
    pub(super) scope_rel: String,
    pub(super) target_rel: String,
    pub(super) workspace_rel: String,
    pub(super) depth: usize,
    pub(super) respect_gitignore: bool,
}

pub(super) struct WalkBudget {
    deadline: Instant,
    visited: usize,
    pub(super) timed_out: bool,
    pub(super) hit_visit_cap: bool,
}

impl WalkBudget {
    pub(super) fn new() -> Self {
        Self {
            deadline: Instant::now() + FS_TOOL_TIMEOUT,
            visited: 0,
            timed_out: false,
            hit_visit_cap: false,
        }
    }

    pub(super) const fn deadline(&self) -> Instant {
        self.deadline
    }

    pub(super) const fn remaining_visits(&self) -> usize {
        MAX_VISITED_ENTRIES.saturating_sub(self.visited)
    }

    pub(super) fn check_deadline(&mut self) -> bool {
        if self.timed_out {
            return false;
        }
        if Instant::now() >= self.deadline {
            self.timed_out = true;
            return false;
        }
        true
    }

    pub(super) const fn apply_list_stop(&mut self, stop: ConfinedListStop) {
        match stop {
            ConfinedListStop::Complete => {}
            ConfinedListStop::EntryCapReached => self.hit_visit_cap = true,
            ConfinedListStop::DeadlineExceeded => self.timed_out = true,
        }
    }

    pub(super) fn record_visit(&mut self) -> bool {
        if self.timed_out {
            return false;
        }
        if self.visited.is_multiple_of(128) && Instant::now() >= self.deadline {
            self.timed_out = true;
            return false;
        }
        if self.visited >= MAX_VISITED_ENTRIES {
            self.hit_visit_cap = true;
            return false;
        }
        self.visited += 1;
        true
    }
}

pub(super) fn resolve_confined_dir_target(
    scope: &CallerWorkspaceScope,
    extra_path: &str,
    respect_gitignore: bool,
    budget: &mut WalkBudget,
    stats: &mut WalkStats,
) -> Result<ResolvedDirTarget, FsToolError> {
    match resolve_confined_target(scope, extra_path, respect_gitignore, false, budget, stats)? {
        ResolvedFsTarget::Dir(dir) => Ok(dir),
        ResolvedFsTarget::File { rel_path, .. } => {
            Err(FsToolError::NotADirectory { path: rel_path })
        }
    }
}

fn open_workspace_scope_root(
    scope: &CallerWorkspaceScope,
    respect_gitignore: bool,
    budget: &mut WalkBudget,
    stats: &mut WalkStats,
) -> Result<(ConfinedDir, String, GitignoreStack), FsToolError> {
    let mut current_dir = ConfinedDir::open_nofollow(&scope.workspace_root).map_err(|source| {
        FsToolError::WorkspaceRootUnavailable {
            source: Box::new(source),
        }
    })?;
    let mut gitignore = GitignoreStack::default();
    let mut workspace_rel = String::new();
    if respect_gitignore {
        gitignore.push_ancestor_dir(&current_dir, &workspace_rel, budget, stats);
    }

    for seg in scope
        .confined_subdir
        .split('/')
        .filter(|segment| !segment.is_empty())
    {
        if seg == ".git" {
            return Err(FsToolError::ForbiddenPath {
                path: String::from(".git"),
            });
        }
        current_dir = current_dir
            .open_subdir_nofollow(OsStr::new(seg))
            .map_err(|source| FsToolError::WorkspaceRootUnavailable {
                source: Box::new(source),
            })?;
        workspace_rel = join_rel_paths(&workspace_rel, seg);
        if respect_gitignore {
            gitignore.push_ancestor_dir(&current_dir, &workspace_rel, budget, stats);
        }
    }

    Ok((current_dir, workspace_rel, gitignore))
}

pub(super) fn resolve_confined_target(
    scope: &CallerWorkspaceScope,
    extra_path: &str,
    respect_gitignore: bool,
    allow_file: bool,
    budget: &mut WalkBudget,
    stats: &mut WalkStats,
) -> Result<ResolvedFsTarget, FsToolError> {
    let (mut current_dir, mut workspace_rel, mut gitignore) =
        open_workspace_scope_root(scope, respect_gitignore, budget, stats)?;

    let segments: Vec<&str> = extra_path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let Some((&leaf, parents)) = segments.split_last() else {
        return Ok(ResolvedFsTarget::Dir(ResolvedDirTarget {
            dir: current_dir,
            scope_rel: String::new(),
            workspace_rel,
            gitignore,
        }));
    };

    let mut scope_rel = String::new();
    for &seg in parents {
        scope_rel = join_rel_paths(&scope_rel, seg);
        if seg == ".git" {
            return Err(FsToolError::ForbiddenPath { path: scope_rel });
        }
        current_dir = current_dir
            .open_subdir_nofollow(OsStr::new(seg))
            .map_err(|err| map_confined_dir_error(err, &scope_rel))?;
        workspace_rel = join_rel_paths(&workspace_rel, seg);
        if respect_gitignore {
            if gitignore.is_ignored(&workspace_rel, true) {
                return Err(FsToolError::IgnoredByGitignore { path: scope_rel });
            }
            gitignore.push_ancestor_dir(&current_dir, &workspace_rel, budget, stats);
        }
    }

    let leaf_scope_rel = join_rel_paths(&scope_rel, leaf);
    if leaf == ".git" {
        return Err(FsToolError::ForbiddenPath {
            path: leaf_scope_rel,
        });
    }
    let Some(stat) = current_dir
        .stat_entry_nofollow(OsStr::new(leaf))
        .map_err(|source| FsToolError::Io {
            path: leaf_scope_rel.clone(),
            source,
        })?
    else {
        return Err(FsToolError::PathNotFound {
            path: leaf_scope_rel,
        });
    };

    match stat.kind {
        ConfinedEntryKind::Directory => {
            let dir = current_dir
                .open_subdir_nofollow(OsStr::new(leaf))
                .map_err(|err| map_confined_dir_error(err, &leaf_scope_rel))?;
            workspace_rel = join_rel_paths(&workspace_rel, leaf);
            if respect_gitignore {
                if gitignore.is_ignored(&workspace_rel, true) {
                    return Err(FsToolError::IgnoredByGitignore {
                        path: leaf_scope_rel,
                    });
                }
                gitignore.push_ancestor_dir(&dir, &workspace_rel, budget, stats);
            }
            Ok(ResolvedFsTarget::Dir(ResolvedDirTarget {
                dir,
                scope_rel: leaf_scope_rel,
                workspace_rel,
                gitignore,
            }))
        }
        ConfinedEntryKind::File => {
            if !allow_file {
                return Err(FsToolError::NotADirectory {
                    path: leaf_scope_rel,
                });
            }
            workspace_rel = join_rel_paths(&workspace_rel, leaf);
            if respect_gitignore && gitignore.is_ignored(&workspace_rel, false) {
                return Err(FsToolError::IgnoredByGitignore {
                    path: leaf_scope_rel,
                });
            }
            Ok(ResolvedFsTarget::File {
                parent_dir: current_dir,
                file_name: OsString::from(leaf),
                rel_path: leaf_scope_rel,
                size_bytes: stat.size_bytes,
            })
        }
        ConfinedEntryKind::Symlink => Err(FsToolError::SymlinkRejected {
            path: leaf_scope_rel,
        }),
        ConfinedEntryKind::Other => Err(FsToolError::UnsupportedFileType {
            path: leaf_scope_rel,
        }),
    }
}

pub(super) struct DirFrameSpec {
    pub(super) scope_rel: String,
    pub(super) target_rel: String,
    pub(super) workspace_rel: String,
    pub(super) depth: usize,
    pub(super) pushed_gitignore: bool,
}

pub(super) fn open_dir_frame(
    dir: ConfinedDir,
    spec: DirFrameSpec,
    budget: &mut WalkBudget,
) -> Result<DirFrame, FsToolError> {
    let (mut entries, stop) = dir
        .list_entries_nofollow_bounded(budget.remaining_visits(), budget.deadline())
        .map_err(|source| FsToolError::Io {
            path: display_scope_path(&spec.scope_rel),
            source,
        })?;
    budget.apply_list_stop(stop);
    entries.sort_by(|a, b| b.name.cmp(&a.name));
    Ok(DirFrame {
        dir,
        entries,
        scope_rel: spec.scope_rel,
        target_rel: spec.target_rel,
        workspace_rel: spec.workspace_rel,
        depth: spec.depth,
        pushed_gitignore: spec.pushed_gitignore,
    })
}

pub(super) fn try_descend_dir(
    parent_dir: &ConfinedDir,
    child: ChildDirSpec<'_>,
    gitignore: &mut GitignoreStack,
    budget: &mut WalkBudget,
    stats: &mut WalkStats,
) -> Result<Option<DirFrame>, FsToolError> {
    if !budget.check_deadline() {
        return Ok(None);
    }
    let child_dir = match parent_dir.open_subdir_nofollow(child.name) {
        Ok(dir) => dir,
        Err(
            ConfinedPathError::NotFound
            | ConfinedPathError::Symlink
            | ConfinedPathError::NotDirectory(_),
        ) => return Ok(None),
        Err(ConfinedPathError::PermissionDenied(_)) => {
            stats.record_unreadable();
            return Ok(None);
        }
        Err(ConfinedPathError::Io(err)) if err.kind() == io::ErrorKind::PermissionDenied => {
            stats.record_unreadable();
            return Ok(None);
        }
        Err(err) => return Err(map_confined_dir_error(err, &child.scope_rel)),
    };
    let pushed = child.respect_gitignore
        && gitignore.push_dir(&child_dir, &child.workspace_rel, budget, stats);
    if budget.timed_out {
        if pushed {
            gitignore.pop();
        }
        return Ok(None);
    }
    match open_dir_frame(
        child_dir,
        DirFrameSpec {
            scope_rel: child.scope_rel,
            target_rel: child.target_rel,
            workspace_rel: child.workspace_rel,
            depth: child.depth,
            pushed_gitignore: pushed,
        },
        budget,
    ) {
        Ok(frame) => {
            if budget.timed_out {
                if pushed {
                    gitignore.pop();
                }
                return Ok(None);
            }
            Ok(Some(frame))
        }
        Err(FsToolError::Io { source, .. }) if source.kind() == io::ErrorKind::PermissionDenied => {
            if pushed {
                gitignore.pop();
            }
            stats.record_unreadable();
            Ok(None)
        }
        Err(err) => {
            if pushed {
                gitignore.pop();
            }
            Err(err)
        }
    }
}

pub(super) fn should_skip_entry(
    entry_name: &str,
    entry_workspace_rel: &str,
    is_dir: bool,
    filter: WalkFilter,
    gitignore: &GitignoreStack,
) -> bool {
    if entry_name == ".git" {
        return true;
    }
    if !filter.include_hidden && entry_name.starts_with('.') {
        return true;
    }
    filter.respect_gitignore && gitignore.is_ignored(entry_workspace_rel, is_dir)
}

fn map_confined_dir_error(err: ConfinedPathError, rel_path: &str) -> FsToolError {
    match err {
        ConfinedPathError::NotFound => FsToolError::PathNotFound {
            path: rel_path.to_owned(),
        },
        ConfinedPathError::Symlink => FsToolError::SymlinkRejected {
            path: rel_path.to_owned(),
        },
        ConfinedPathError::NotDirectory(_) => FsToolError::NotADirectory {
            path: rel_path.to_owned(),
        },
        ConfinedPathError::NotRegular => FsToolError::UnsupportedFileType {
            path: rel_path.to_owned(),
        },
        ConfinedPathError::OutsideRoot => FsToolError::InvalidPath {
            raw: rel_path.to_owned(),
            reason: "path escapes confined workspace.",
            source: None,
        },
        ConfinedPathError::PermissionDenied(source) | ConfinedPathError::Io(source) => {
            FsToolError::Io {
                path: rel_path.to_owned(),
                source,
            }
        }
    }
}

pub(super) fn display_scope_path(rel_path: &str) -> String {
    if rel_path.is_empty() {
        String::from(".")
    } else {
        rel_path.to_owned()
    }
}

pub(super) fn serialized_item_bytes<T: serde::Serialize>(item: &T) -> Result<usize, FsToolError> {
    serde_json::to_string(item)
        .map(|s| s.len().saturating_add(1))
        .map_err(FsToolError::Serialize)
}
