// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::time::{Duration, Instant};

use beamshift_confined_fs::{ConfinedDir, ConfinedEntryKind, ConfinedListStop};

use super::WorkspaceRepoEntry;

pub(crate) const MAX_DISCOVERY_DEPTH: usize = 4;
pub(crate) const MAX_VISITED_DIRS: usize = 2_500;
pub(crate) const MAX_DISCOVERED_REPOS: usize = 256;
pub(crate) const DISCOVERY_TIME_BUDGET: Duration = Duration::from_secs(2);
const MAX_ENTRIES_PER_DIR: usize = 1_024;

const SKIPPED_DIR_NAMES: &[&str] = &[
    ".cache",
    ".git",
    ".repo",
    "node_modules",
    "target",
    "out",
    "build",
    "dist",
    ".venv",
    "vendor",
    ".nix",
    "__pycache__",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MultiGitDiscovery {
    pub(crate) repos: Vec<WorkspaceRepoEntry>,
    pub(crate) truncated: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DiscoveryLimits {
    pub(crate) max_depth: usize,
    pub(crate) max_visited_dirs: usize,
    pub(crate) max_repos: usize,
    pub(crate) time_budget: Duration,
}

impl Default for DiscoveryLimits {
    fn default() -> Self {
        Self {
            max_depth: MAX_DISCOVERY_DEPTH,
            max_visited_dirs: MAX_VISITED_DIRS,
            max_repos: MAX_DISCOVERED_REPOS,
            time_budget: DISCOVERY_TIME_BUDGET,
        }
    }
}

#[must_use]
pub(crate) fn discover_multi_git(root_dir: &ConfinedDir) -> MultiGitDiscovery {
    discover_multi_git_with_limits(root_dir, DiscoveryLimits::default())
}

#[must_use]
pub(crate) fn discover_multi_git_with_limits(
    root_dir: &ConfinedDir,
    limits: DiscoveryLimits,
) -> MultiGitDiscovery {
    let deadline = Instant::now() + limits.time_budget;
    let mut repos = Vec::new();
    let mut truncated = false;
    let mut visited_dirs = 0_usize;
    let mut queue: VecDeque<(String, ConfinedDir, usize)> = VecDeque::new();

    enqueue_child_dirs(
        root_dir,
        "",
        0,
        limits.max_depth,
        deadline,
        &mut queue,
        &mut truncated,
    );

    while let Some((rel_path, dir, depth)) = queue.pop_front() {
        if Instant::now() >= deadline
            || visited_dirs >= limits.max_visited_dirs
            || repos.len() >= limits.max_repos
        {
            truncated = true;
            break;
        }
        visited_dirs = visited_dirs.saturating_add(1);

        if is_git_repo_dir(&dir) {
            repos.push(WorkspaceRepoEntry {
                rel_path,
                name: None,
                remote: None,
                revision: None,
                groups: Vec::new(),
            });
            if repos.len() >= limits.max_repos {
                if !queue.is_empty() {
                    truncated = true;
                }
                break;
            }
            continue;
        }

        if depth < limits.max_depth {
            enqueue_child_dirs(
                &dir,
                &rel_path,
                depth,
                limits.max_depth,
                deadline,
                &mut queue,
                &mut truncated,
            );
        }
    }

    repos.sort_by(|left, right| left.rel_path.cmp(&right.rel_path));
    MultiGitDiscovery { repos, truncated }
}

fn enqueue_child_dirs(
    parent: &ConfinedDir,
    parent_rel: &str,
    parent_depth: usize,
    max_depth: usize,
    deadline: Instant,
    queue: &mut VecDeque<(String, ConfinedDir, usize)>,
    truncated: &mut bool,
) {
    if parent_depth >= max_depth {
        return;
    }
    let Ok((entries, stop)) = parent.list_entries_nofollow_bounded(MAX_ENTRIES_PER_DIR, deadline)
    else {
        return;
    };
    if stop != ConfinedListStop::Complete {
        *truncated = true;
    }
    let mut dir_names: Vec<String> = entries
        .into_iter()
        .filter(|entry| entry.kind == ConfinedEntryKind::Directory)
        .filter_map(|entry| entry.name.into_string().ok())
        .filter(|name| !should_skip_dir_name(name))
        .collect();
    dir_names.sort();

    for name in dir_names {
        if Instant::now() >= deadline {
            *truncated = true;
            break;
        }
        let Ok(child_dir) = parent.open_subdir_nofollow(OsStr::new(&name)) else {
            continue;
        };
        let child_rel = if parent_rel.is_empty() {
            name
        } else {
            format!("{parent_rel}/{name}")
        };
        queue.push_back((child_rel, child_dir, parent_depth + 1));
    }
}

fn is_git_repo_dir(dir: &ConfinedDir) -> bool {
    matches!(
        dir.stat_entry_nofollow(OsStr::new(".git")),
        Ok(Some(stat)) if matches!(stat.kind, ConfinedEntryKind::Directory | ConfinedEntryKind::File)
    )
}

fn should_skip_dir_name(name: &str) -> bool {
    SKIPPED_DIR_NAMES.contains(&name)
}
