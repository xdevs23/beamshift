// SPDX-License-Identifier: AGPL-3.0-only

mod cache;
pub(crate) mod discovery;
pub(crate) mod repo_manifest;
mod repo_manifest_fs;
pub(crate) mod repo_worktrees;
mod repo_worktrees_git;
pub(crate) mod scan;
#[cfg(test)]
mod tests;

use std::ffi::OsStr;
use std::path::Path;
use std::sync::OnceLock;

use beamshift_confined_fs::ConfinedDir;
use tokio::sync::Semaphore;

pub(crate) use self::cache::{inspect_workspace_topology_async, inspect_workspace_topology_sync};

pub(crate) const MAX_MULTI_REPO_GIT_CONCURRENCY: usize = 4;

const PROMPT_SAMPLE_REPOS_LIMIT: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WorkspaceVcsKind {
    SingleGit,
    RepoManifest,
    MultiGit,
    PlainDirectory,
}

impl WorkspaceVcsKind {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::SingleGit => "single-git",
            Self::RepoManifest => "repo-manifest",
            Self::MultiGit => "multi-git",
            Self::PlainDirectory => "plain-directory",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceRepoEntry {
    pub(crate) rel_path: String,
    pub(crate) name: Option<String>,
    pub(crate) remote: Option<String>,
    pub(crate) revision: Option<String>,
    pub(crate) groups: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkspaceVcsTopology {
    SingleGit,
    RepoManifest {
        manifest_file: String,
        local_manifests: Vec<String>,
        default_remote: Option<String>,
        default_revision: Option<String>,
        repos: Vec<WorkspaceRepoEntry>,
    },
    MultiGit {
        repos: Vec<WorkspaceRepoEntry>,
        truncated: bool,
    },
    PlainDirectory,
}

impl WorkspaceVcsTopology {
    #[must_use]
    pub(crate) const fn kind(&self) -> WorkspaceVcsKind {
        match self {
            Self::SingleGit => WorkspaceVcsKind::SingleGit,
            Self::RepoManifest { .. } => WorkspaceVcsKind::RepoManifest,
            Self::MultiGit { .. } => WorkspaceVcsKind::MultiGit,
            Self::PlainDirectory => WorkspaceVcsKind::PlainDirectory,
        }
    }

    #[must_use]
    pub(crate) fn repos(&self) -> &[WorkspaceRepoEntry] {
        match self {
            Self::RepoManifest { repos, .. } | Self::MultiGit { repos, .. } => repos.as_slice(),
            Self::SingleGit | Self::PlainDirectory => &[],
        }
    }

    #[must_use]
    pub(crate) const fn is_truncated(&self) -> bool {
        match self {
            Self::MultiGit { truncated, .. } => *truncated,
            Self::SingleGit | Self::RepoManifest { .. } | Self::PlainDirectory => false,
        }
    }

    #[must_use]
    pub(crate) const fn is_multi_repo(&self) -> bool {
        matches!(self, Self::RepoManifest { .. } | Self::MultiGit { .. })
    }

    #[must_use]
    pub(crate) fn resolve_repo_for_path(&self, rel_path: &str) -> Option<&WorkspaceRepoEntry> {
        let trimmed = rel_path.trim().trim_matches('/');
        if trimmed.is_empty() {
            return None;
        }
        let repos = self.repos();
        if repos.is_empty() {
            return None;
        }
        let mut candidate = trimmed;
        loop {
            if let Ok(idx) = repos.binary_search_by(|entry| entry.rel_path.as_str().cmp(candidate))
            {
                return repos.get(idx);
            }
            let (parent, _) = candidate.rsplit_once('/')?;
            candidate = parent;
        }
    }

    #[must_use]
    pub(crate) fn repos_under_prefix(&self, rel_prefix: &str) -> Vec<&WorkspaceRepoEntry> {
        let trimmed = rel_prefix.trim().trim_matches('/');
        if trimmed.is_empty() {
            return self.repos().iter().collect();
        }
        self.repos()
            .iter()
            .filter(|entry| {
                entry.rel_path == trimmed
                    || entry
                        .rel_path
                        .strip_prefix(trimmed)
                        .is_some_and(|rest| rest.starts_with('/'))
            })
            .collect()
    }
}

#[must_use]
pub(crate) fn format_agent_topology_summary(topology: &WorkspaceVcsTopology) -> String {
    match topology {
        WorkspaceVcsTopology::SingleGit => {
            String::from("Workspace VCS topology: SingleGit (single Git repository at root).")
        }
        WorkspaceVcsTopology::RepoManifest {
            manifest_file,
            repos,
            ..
        } => {
            let count = repos.len();
            let sample = format_sample_repo_paths(repos);
            if sample.is_empty() {
                format!(
                    "Workspace VCS topology: RepoManifest (.repo/{manifest_file}, {count} repositories; pass a repo-relative `path` to `git_*` tools)."
                )
            } else {
                format!(
                    "Workspace VCS topology: RepoManifest (.repo/{manifest_file}, {count} repositories; pass a repo-relative `path` to `git_*` tools; sample paths: {sample})."
                )
            }
        }
        WorkspaceVcsTopology::MultiGit { repos, truncated } => {
            let count = repos.len();
            let suffix = if *truncated { "+" } else { "" };
            let sample = format_sample_repo_paths(repos);
            if sample.is_empty() {
                format!(
                    "Workspace VCS topology: MultiGit ({count}{suffix} nested Git repositories; pass a repo-relative `path` to `git_*` tools)."
                )
            } else {
                format!(
                    "Workspace VCS topology: MultiGit ({count}{suffix} nested Git repositories; pass a repo-relative `path` to `git_*` tools; sample paths: {sample})."
                )
            }
        }
        WorkspaceVcsTopology::PlainDirectory => String::from(
            "Workspace VCS topology: PlainDirectory (no Git repository or .repo manifest detected at root).",
        ),
    }
}

fn format_sample_repo_paths(repos: &[WorkspaceRepoEntry]) -> String {
    repos
        .iter()
        .take(PROMPT_SAMPLE_REPOS_LIMIT)
        .map(|entry| entry.rel_path.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

#[must_use]
pub(crate) fn multi_repo_git_semaphore() -> &'static Semaphore {
    static SEMAPHORE: OnceLock<Semaphore> = OnceLock::new();
    SEMAPHORE.get_or_init(|| Semaphore::new(MAX_MULTI_REPO_GIT_CONCURRENCY))
}

#[must_use]
pub(crate) fn open_confined_repo_dir(workspace_root: &Path, rel_path: &str) -> Option<ConfinedDir> {
    let mut current = ConfinedDir::open_nofollow(workspace_root).ok()?;
    for segment in rel_path.split('/').filter(|seg| !seg.is_empty()) {
        current = current.open_subdir_nofollow(OsStr::new(segment)).ok()?;
    }
    Some(current)
}
