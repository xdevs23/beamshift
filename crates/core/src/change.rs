// SPDX-License-Identifier: AGPL-3.0-only

use crate::access::{AccessLinkId, AuthSessionId, RoleId};
use crate::project::ProjectId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChangeTopic {
    System,
    Projects,
    Tabs,
    Board,
    Ledger,
    Catalog,
    Hostdo,
    Voice,
    Schedules,
    Access,
    HostTls,
    DaemonRollout,
    ManagerDrafts,
    CodingDrafts,
    BoardDrafts,
    GitPrompts,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChangeScope {
    Global,
    Projects,
    Project(ProjectId),
    HomeTerminal,
    Scratch,
    HostHarnesses,
    HostCommands,
    HostDashboard,
    HostNetwork,
    Catalog,
    Voice,
    Access,
    AccessRole(RoleId),
    AccessLink(AccessLinkId),
    AuthSession(AuthSessionId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeSignal {
    pub topic: ChangeTopic,
    pub scope: ChangeScope,
}

impl ChangeSignal {
    #[must_use]
    pub const fn new(topic: ChangeTopic) -> Self {
        Self {
            topic,
            scope: ChangeScope::Global,
        }
    }

    #[must_use]
    pub const fn scoped(topic: ChangeTopic, scope: ChangeScope) -> Self {
        Self { topic, scope }
    }

    #[must_use]
    pub const fn for_project(topic: ChangeTopic, project_id: ProjectId) -> Self {
        Self {
            topic,
            scope: ChangeScope::Project(project_id),
        }
    }
}

pub trait ChangeBus: Send + Sync {
    fn publish(&self, signal: ChangeSignal);
}
