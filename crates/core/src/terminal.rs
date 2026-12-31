// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::PathBuf;

use beamshift_contracts::HarnessId;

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
    HostLogin { harness: HarnessId },
}

impl TabOwner {
    #[must_use]
    pub const fn project_id(&self) -> Option<&ProjectId> {
        match self {
            Self::Project(project_id) => Some(project_id),
            Self::Scratch(_) | Self::HostLogin { .. } => None,
        }
    }

    #[must_use]
    pub const fn scratch(&self) -> Option<&ScratchSession> {
        match self {
            Self::Project(_) | Self::HostLogin { .. } => None,
            Self::Scratch(session) => Some(session),
        }
    }

    #[must_use]
    pub const fn host_login_harness(&self) -> Option<&HarnessId> {
        match self {
            Self::HostLogin { harness } => Some(harness),
            Self::Project(_) | Self::Scratch(_) => None,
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
    HostCommand {
        owner: TabOwner,
        program: PathBuf,
        args: Vec<String>,
        env: Vec<(String, String)>,
        workdir: String,
        label: String,
    },
}

impl LaunchSpec {
    #[must_use]
    pub fn owner(&self) -> TabOwner {
        match self {
            Self::LaunchVm { owner, .. }
            | Self::AttachVm { owner, .. }
            | Self::HostCommand { owner, .. } => owner.clone(),
            Self::LocalShell { project_id, .. } => TabOwner::Project(project_id.clone()),
        }
    }
}

pub trait TerminalBackend: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn is_ready(&self) -> Result<bool, Self::Error>;

    fn list_tabs(&self, project_id: Option<&ProjectId>) -> Result<Vec<TabMeta>, Self::Error>;

    fn get_tab(&self, id: &TabId) -> Result<Option<TabMeta>, Self::Error>;

    fn open_tab(&self, spec: LaunchSpec, size: TerminalSize) -> Result<TabMeta, Self::Error>;

    fn close_tab(&self, id: &TabId) -> Result<bool, Self::Error>;

    fn write_input(&self, id: &TabId, bytes: &[u8]) -> Result<(), Self::Error>;

    fn resize(&self, id: &TabId, size: TerminalSize) -> Result<(), Self::Error>;

    fn scroll(&self, id: &TabId, delta_lines: i32) -> Result<(), Self::Error>;

    fn stop_vm(&self, vm_id: &str) -> Result<(), Self::Error>;
}

pub trait ClipboardLifecycle: Send + Sync {
    fn bind_vm(&self, tab_id: &TabId, vm_id: &str);

    fn release_tab(&self, tab_id: &TabId, owner: &TabOwner);
}

pub trait TabExitHook: Send + Sync {
    fn tab_exited(&self, meta: &TabMeta);

    fn tab_closed(&self, _tab_id: &TabId, _owner: &TabOwner) {}
}
