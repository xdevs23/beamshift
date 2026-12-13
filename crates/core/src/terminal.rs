// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::PathBuf;

use crate::project::ProjectId;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TabId(String);

impl TabId {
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

impl fmt::Display for TabId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for TabId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSize {
    cols: u16,
    rows: u16,
}

impl TerminalSize {
    #[must_use]
    pub const fn new(cols: u16, rows: u16) -> Option<Self> {
        if cols == 0 || rows == 0 {
            return None;
        }
        Some(Self { cols, rows })
    }

    #[must_use]
    pub const fn cols(self) -> u16 {
        self.cols
    }

    #[must_use]
    pub const fn rows(self) -> u16 {
        self.rows
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabKind {
    Vm,
    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabState {
    Booting,
    Running,
    Exited { code: i32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScratchSession {
    pub name: String,
    pub dir: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabOwner {
    Project(ProjectId),
    Scratch(ScratchSession),
}

impl TabOwner {
    #[must_use]
    pub const fn project_id(&self) -> Option<&ProjectId> {
        match self {
            Self::Project(project_id) => Some(project_id),
            Self::Scratch(_) => None,
        }
    }

    #[must_use]
    pub const fn scratch(&self) -> Option<&ScratchSession> {
        match self {
            Self::Project(_) => None,
            Self::Scratch(session) => Some(session),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabMeta {
    pub id: TabId,
    pub owner: TabOwner,
    pub kind: TabKind,
    pub label: String,
    pub entrypoint: Option<String>,
    pub vm_id: Option<String>,
    pub workdir: Option<String>,
    pub title: Option<String>,
    pub state: TabState,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchSpec {
    LaunchVm {
        owner: TabOwner,
        workdir: String,
        git_repo_dir: Option<PathBuf>,
        entrypoint: Option<String>,
        label: String,
    },
    AttachVm {
        owner: TabOwner,
        vm_id: String,
        label: String,
    },
    LocalShell {
        project_id: ProjectId,
        project_path: String,
        label: String,
    },
}

pub trait TerminalBackend: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// Reports whether the terminal backend is ready to host sessions.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if checking backend readiness fails.
    fn is_ready(&self) -> Result<bool, Self::Error>;

    /// Lists active terminal tabs, optionally filtered to a single project.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if querying tab state fails.
    fn list_tabs(&self, project_id: Option<&ProjectId>) -> Result<Vec<TabMeta>, Self::Error>;

    /// Looks up a single terminal tab by identifier.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if querying tab state fails.
    fn get_tab(&self, id: &TabId) -> Result<Option<TabMeta>, Self::Error>;

    /// Opens a new PTY terminal tab for the given launch or attach specification.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if spawning the PTY or child command fails.
    fn open_tab(&self, spec: LaunchSpec, size: TerminalSize) -> Result<TabMeta, Self::Error>;

    /// Closes a terminal tab, detaching any attached VM without stopping it.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if closing the session fails.
    fn close_tab(&self, id: &TabId) -> Result<bool, Self::Error>;

    /// Writes raw input bytes to the session PTY.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the tab does not exist or writing fails.
    fn write_input(&self, id: &TabId, bytes: &[u8]) -> Result<(), Self::Error>;

    /// Resizes the session PTY and terminal grid.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the tab does not exist or resizing fails.
    fn resize(&self, id: &TabId, size: TerminalSize) -> Result<(), Self::Error>;

    /// Scrolls the viewport history (`delta > 0` scrolls up, `0` jumps to live bottom).
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the tab does not exist.
    fn scroll(&self, id: &TabId, delta_lines: i32) -> Result<(), Self::Error>;

    /// Stops a running VM via the configured VM manager and closes any tabs attached to it.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if invoking the VM manager fails.
    fn stop_vm(&self, vm_id: &str) -> Result<(), Self::Error>;
}
