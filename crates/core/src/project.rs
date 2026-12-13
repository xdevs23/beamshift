// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectId(String);

impl ProjectId {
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

impl fmt::Display for ProjectId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for ProjectId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProjectSourceKind {
    Local,
    ManagedGit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownProjectSourceKind {
    pub raw: String,
}

impl fmt::Display for UnknownProjectSourceKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown project source kind: {}", self.raw)
    }
}

impl Error for UnknownProjectSourceKind {}

impl ProjectSourceKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::ManagedGit => "managed_git",
        }
    }
}

impl fmt::Display for ProjectSourceKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ProjectSourceKind {
    type Err = UnknownProjectSourceKind;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "local" => Ok(Self::Local),
            "managed_git" => Ok(Self::ManagedGit),
            other => Err(UnknownProjectSourceKind {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub id: ProjectId,
    pub name: String,
    pub root_path: String,
    pub source_kind: ProjectSourceKind,
    pub remote_url: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl Project {
    #[must_use]
    pub fn managed_git_dir(&self) -> Option<&Path> {
        match self.source_kind {
            ProjectSourceKind::ManagedGit => Some(Path::new(&self.root_path)),
            ProjectSourceKind::Local => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewProject {
    pub id: ProjectId,
    pub name: String,
    pub root_path: String,
    pub source_kind: ProjectSourceKind,
    pub remote_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectUpdate {
    pub id: ProjectId,
    pub name: String,
    pub root_path: Option<String>,
}

pub trait ProjectStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// Returns all stored projects ordered by creation time.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if querying the store fails.
    fn list_projects(&self) -> Result<Vec<Project>, Self::Error>;

    /// Looks up a single project by identifier.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if querying the store fails.
    fn get_project(&self, id: &ProjectId) -> Result<Option<Project>, Self::Error>;

    /// Persists a new project and returns the stored record.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if inserting fails or violates uniqueness constraints.
    fn create_project(&self, input: &NewProject) -> Result<Project, Self::Error>;

    /// Updates an existing project's name and root path, returning `None` when not found.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if updating fails or violates uniqueness constraints.
    fn update_project(&self, input: &ProjectUpdate) -> Result<Option<Project>, Self::Error>;

    /// Deletes a project by identifier, returning `true` if a row was removed.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if deleting fails.
    fn delete_project(&self, id: &ProjectId) -> Result<bool, Self::Error>;
}
