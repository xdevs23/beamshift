// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitFileGroupWire {
    Conflict,
    Staged,
    Unstaged,
    Untracked,
    #[serde(other)]
    Unknown,
}

impl GitFileGroupWire {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Conflict => "conflict",
            Self::Staged => "staged",
            Self::Unstaged => "unstaged",
            Self::Untracked => "untracked",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitFileChangeKindWire {
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
    Untracked,
    Conflict,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitChangedFileDto {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub group: GitFileGroupWire,
    pub kind: GitFileChangeKindWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<u64>,
    #[serde(default)]
    pub binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum GitHeadState {
    Branch {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upstream: Option<String>,
        #[serde(default)]
        ahead: u32,
        #[serde(default)]
        behind: u32,
    },
    Detached {
        short_sha: String,
    },
    Unborn {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    #[serde(other)]
    Unknown,
}

impl GitHeadState {
    #[must_use]
    pub fn upstream(&self) -> Option<&str> {
        match self {
            Self::Branch { upstream, .. } => upstream.as_deref(),
            Self::Detached { .. } | Self::Unborn { .. } | Self::Unknown => None,
        }
    }

    #[must_use]
    pub const fn ahead(&self) -> u32 {
        match self {
            Self::Branch { ahead, .. } => *ahead,
            Self::Detached { .. } | Self::Unborn { .. } | Self::Unknown => 0,
        }
    }

    #[must_use]
    pub const fn behind(&self) -> u32 {
        match self {
            Self::Branch { behind, .. } => *behind,
            Self::Detached { .. } | Self::Unborn { .. } | Self::Unknown => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitRepoSnapshot {
    pub head: GitHeadState,
    #[serde(default)]
    pub has_remote: bool,
    #[serde(default)]
    pub conflicts: Vec<GitChangedFileDto>,
    #[serde(default)]
    pub staged: Vec<GitChangedFileDto>,
    #[serde(default)]
    pub unstaged: Vec<GitChangedFileDto>,
    #[serde(default)]
    pub untracked: Vec<GitChangedFileDto>,
    #[serde(default)]
    pub total_additions: u64,
    #[serde(default)]
    pub total_deletions: u64,
}

impl GitRepoSnapshot {
    #[must_use]
    pub fn total_changed_files(&self) -> usize {
        self.conflicts.len() + self.staged.len() + self.unstaged.len() + self.untracked.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum GitRepoStatus {
    NotGitRepo,
    Repo(GitRepoSnapshot),
    #[serde(other)]
    Unknown,
}

impl GitRepoStatus {
    #[must_use]
    pub const fn is_git_repo(&self) -> bool {
        matches!(self, Self::Repo(_))
    }

    #[must_use]
    pub const fn as_repo(&self) -> Option<&GitRepoSnapshot> {
        match self {
            Self::Repo(snapshot) => Some(snapshot),
            Self::NotGitRepo | Self::Unknown => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkspaceVcsTopologyWire {
    #[default]
    SingleGit,
    RepoManifest,
    MultiGit,
    PlainDirectory,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceGitRepoDto {
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusResponse {
    #[serde(default)]
    pub is_primary_worktree: bool,
    pub repo: GitRepoStatus,
    #[serde(default)]
    pub topology: WorkspaceVcsTopologyWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repos: Vec<WorkspaceGitRepoDto>,
    #[serde(default)]
    pub repos_truncated: bool,
}

impl GitStatusResponse {
    #[must_use]
    pub const fn not_a_git_repo(is_primary_worktree: bool) -> Self {
        Self {
            is_primary_worktree,
            repo: GitRepoStatus::NotGitRepo,
            topology: WorkspaceVcsTopologyWire::PlainDirectory,
            selected_repo: None,
            repos: Vec::new(),
            repos_truncated: false,
        }
    }

    #[must_use]
    pub const fn is_git_repo(&self) -> bool {
        self.repo.is_git_repo()
    }

    #[must_use]
    pub const fn is_multi_repo(&self) -> bool {
        matches!(
            self.topology,
            WorkspaceVcsTopologyWire::RepoManifest | WorkspaceVcsTopologyWire::MultiGit
        )
    }

    #[must_use]
    pub const fn has_git_workspace(&self) -> bool {
        self.repo.is_git_repo() || self.is_multi_repo()
    }

    #[must_use]
    pub const fn as_repo(&self) -> Option<&GitRepoSnapshot> {
        self.repo.as_repo()
    }

    #[must_use]
    pub fn total_changed_files(&self) -> usize {
        self.as_repo()
            .map_or(0, GitRepoSnapshot::total_changed_files)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitStatusQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiffQuery {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub group: GitFileGroupWire,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitDiffLineKindWire {
    Context,
    Addition,
    Deletion,
    Meta,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiffLineDto {
    pub kind: GitDiffLineKindWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_line: Option<u32>,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiffHunkDto {
    pub header: String,
    pub lines: Vec<GitDiffLineDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitFileDiffResponse {
    pub path: String,
    pub group: GitFileGroupWire,
    pub is_binary: bool,
    pub truncated: bool,
    pub additions: u64,
    pub deletions: u64,
    pub hunks: Vec<GitDiffHunkDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitSyncAction {
    Fetch,
    Pull,
    Push,
}

impl GitSyncAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fetch => "fetch",
            Self::Pull => "pull",
            Self::Push => "push",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GitSyncActionWire {
    Fetch,
    Pull,
    Push,
    #[serde(other)]
    Unknown,
}

impl GitSyncActionWire {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fetch => GitSyncAction::Fetch.as_str(),
            Self::Pull => GitSyncAction::Pull.as_str(),
            Self::Push => GitSyncAction::Push.as_str(),
            Self::Unknown => "unknown",
        }
    }
}

impl From<GitSyncAction> for GitSyncActionWire {
    fn from(action: GitSyncAction) -> Self {
        match action {
            GitSyncAction::Fetch => Self::Fetch,
            GitSyncAction::Pull => Self::Pull,
            GitSyncAction::Push => Self::Push,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitSyncRequest {
    #[serde(default)]
    pub worktree_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitSyncResponse {
    pub action: GitSyncActionWire,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub status: GitStatusResponse,
}
