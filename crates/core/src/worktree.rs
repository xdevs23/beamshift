// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use crate::project::{NewProject, Project, ProjectId};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorktreeId(String);

impl WorktreeId {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl fmt::Display for WorktreeId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for WorktreeId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectWorktree {
    pub id: WorktreeId,
    pub project_id: ProjectId,
    pub name: String,
    pub branch: Option<String>,
    pub path: String,
    pub is_primary: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProjectWorktree {
    pub id: WorktreeId,
    pub project_id: ProjectId,
    pub name: String,
    pub branch: Option<String>,
    pub path: String,
    pub is_primary: bool,
}

pub trait WorktreeStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn list_worktrees(&self, project_id: &ProjectId) -> Result<Vec<ProjectWorktree>, Self::Error>;

    fn list_all_worktrees(&self) -> Result<Vec<ProjectWorktree>, Self::Error>;

    fn get_worktree(&self, id: &WorktreeId) -> Result<Option<ProjectWorktree>, Self::Error>;

    fn get_primary_worktree(
        &self,
        project_id: &ProjectId,
    ) -> Result<Option<ProjectWorktree>, Self::Error>;

    fn create_worktree(&self, input: &NewProjectWorktree) -> Result<ProjectWorktree, Self::Error>;

    fn create_project_with_primary_worktree(
        &self,
        project: &NewProject,
        worktree: &NewProjectWorktree,
    ) -> Result<(Project, ProjectWorktree), Self::Error>;

    fn touch_worktree(&self, id: &WorktreeId) -> Result<Option<ProjectWorktree>, Self::Error>;

    fn delete_worktree(&self, id: &WorktreeId) -> Result<bool, Self::Error>;
}
