// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::Path;
use std::str::FromStr;

pub const IMPLICIT_HOME_PROJECT_ID: &str = "__beamshift_home__";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProjectId(String);

impl ProjectId {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn implicit_home() -> Self {
        Self(String::from(IMPLICIT_HOME_PROJECT_ID))
    }

    #[must_use]
    pub fn is_implicit_home(&self) -> bool {
        self.0 == IMPLICIT_HOME_PROJECT_ID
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
    pub is_implicit: bool,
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

    fn list_projects(&self) -> Result<Vec<Project>, Self::Error>;

    fn get_project(&self, id: &ProjectId) -> Result<Option<Project>, Self::Error>;

    fn get_explicit_project(&self, id: &ProjectId) -> Result<Option<Project>, Self::Error> {
        Ok(self.get_project(id)?.filter(|project| !project.is_implicit))
    }

    fn ensure_implicit_home_project(&self, home_dir: &str) -> Result<Project, Self::Error>;

    fn create_project(&self, input: &NewProject) -> Result<Project, Self::Error>;

    fn update_project(&self, input: &ProjectUpdate) -> Result<Option<Project>, Self::Error>;

    fn delete_project(&self, id: &ProjectId) -> Result<bool, Self::Error>;
}
