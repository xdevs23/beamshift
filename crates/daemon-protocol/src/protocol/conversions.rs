// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{
    LaunchSpec, ScratchSession, TabId, TabKind, TabMeta, TabOwner, TabState,
};

use super::{LaunchSpecWire, TabKindWire, TabMetaWire, TabOwnerWire, TabStateWire};

impl From<TabMeta> for TabMetaWire {
    fn from(meta: TabMeta) -> Self {
        Self {
            id: meta.id.into_inner(),
            owner: meta.owner.into(),
            kind: meta.kind.into(),
            label: meta.label,
            entrypoint: meta.entrypoint,
            vm_id: meta.vm_id,
            workdir: meta.workdir,
            title: meta.title,
            state: meta.state.into(),
            created_at: meta.created_at,
        }
    }
}

impl From<TabMetaWire> for TabMeta {
    fn from(wire: TabMetaWire) -> Self {
        Self {
            id: TabId::new(wire.id),
            owner: wire.owner.into(),
            kind: wire.kind.into(),
            label: wire.label,
            entrypoint: wire.entrypoint,
            vm_id: wire.vm_id,
            workdir: wire.workdir,
            title: wire.title,
            state: wire.state.into(),
            created_at: wire.created_at,
        }
    }
}

impl From<TabOwner> for TabOwnerWire {
    fn from(owner: TabOwner) -> Self {
        match owner {
            TabOwner::Project(project_id) => Self::Project {
                project_id: project_id.into_inner(),
            },
            TabOwner::Scratch(session) => Self::Scratch {
                name: session.name,
                dir: session.dir,
            },
            TabOwner::HostLogin { harness } => Self::HostLogin { harness },
        }
    }
}

impl From<TabOwnerWire> for TabOwner {
    fn from(wire: TabOwnerWire) -> Self {
        match wire {
            TabOwnerWire::Project { project_id } => Self::Project(ProjectId::new(project_id)),
            TabOwnerWire::Scratch { name, dir } => Self::Scratch(ScratchSession { name, dir }),
            TabOwnerWire::HostLogin { harness } => Self::HostLogin { harness },
        }
    }
}

impl From<TabKind> for TabKindWire {
    fn from(kind: TabKind) -> Self {
        match kind {
            TabKind::Vm => Self::Vm,
            TabKind::Local => Self::Local,
        }
    }
}

impl From<TabKindWire> for TabKind {
    fn from(wire: TabKindWire) -> Self {
        match wire {
            TabKindWire::Vm => Self::Vm,
            TabKindWire::Local => Self::Local,
        }
    }
}

impl From<TabState> for TabStateWire {
    fn from(state: TabState) -> Self {
        match state {
            TabState::Booting => Self::Booting,
            TabState::Running => Self::Running,
            TabState::Exited { code } => Self::Exited { code },
        }
    }
}

impl From<TabStateWire> for TabState {
    fn from(wire: TabStateWire) -> Self {
        match wire {
            TabStateWire::Booting => Self::Booting,
            TabStateWire::Running => Self::Running,
            TabStateWire::Exited { code } => Self::Exited { code },
        }
    }
}

impl From<LaunchSpec> for LaunchSpecWire {
    fn from(spec: LaunchSpec) -> Self {
        match spec {
            LaunchSpec::LaunchVm {
                owner,
                workdir,
                git_repo_dir,
                entrypoint,
                label,
            } => Self::LaunchVm {
                owner: owner.into(),
                workdir,
                git_repo_dir,
                entrypoint,
                label,
            },
            LaunchSpec::AttachVm {
                owner,
                vm_id,
                label,
            } => Self::AttachVm {
                owner: owner.into(),
                vm_id,
                label,
            },
            LaunchSpec::LocalShell {
                project_id,
                project_path,
                label,
            } => Self::LocalShell {
                project_id: project_id.into_inner(),
                project_path,
                label,
            },
            LaunchSpec::HostCommand {
                owner,
                program,
                args,
                env,
                workdir,
                label,
            } => Self::HostCommand {
                owner: owner.into(),
                program,
                args,
                env,
                workdir,
                label,
            },
        }
    }
}

impl From<LaunchSpecWire> for LaunchSpec {
    fn from(wire: LaunchSpecWire) -> Self {
        match wire {
            LaunchSpecWire::LaunchVm {
                owner,
                workdir,
                git_repo_dir,
                entrypoint,
                label,
            } => Self::LaunchVm {
                owner: owner.into(),
                workdir,
                git_repo_dir,
                entrypoint,
                label,
            },
            LaunchSpecWire::AttachVm {
                owner,
                vm_id,
                label,
            } => Self::AttachVm {
                owner: owner.into(),
                vm_id,
                label,
            },
            LaunchSpecWire::LocalShell {
                project_id,
                project_path,
                label,
            } => Self::LocalShell {
                project_id: ProjectId::new(project_id),
                project_path,
                label,
            },
            LaunchSpecWire::HostCommand {
                owner,
                program,
                args,
                env,
                workdir,
                label,
            } => Self::HostCommand {
                owner: owner.into(),
                program,
                args,
                env,
                workdir,
                label,
            },
        }
    }
}
