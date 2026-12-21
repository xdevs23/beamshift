// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::project::ProjectId;

use super::permissions::{AccessParseError, Permission, PermissionRegistry, PermissionTargetKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PermissionLedgerKind {
    Role,
    Project,
}

pub const ALL_PERMISSION_LEDGERS: &[PermissionLedgerKind] =
    &[PermissionLedgerKind::Role, PermissionLedgerKind::Project];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LedgerEventType {
    Granted,
    Revoked,
}

impl LedgerEventType {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Granted => "granted",
            Self::Revoked => "revoked",
        }
    }
}

impl fmt::Display for LedgerEventType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for LedgerEventType {
    type Err = AccessParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "granted" => Ok(Self::Granted),
            "revoked" => Ok(Self::Revoked),
            other => Err(AccessParseError::UnknownLedgerEventType {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PermissionScope {
    Global,
    Project(ProjectId),
}

impl PermissionScope {
    #[must_use]
    pub const fn ledger_kind(&self) -> PermissionLedgerKind {
        match self {
            Self::Global => PermissionLedgerKind::Role,
            Self::Project(_) => PermissionLedgerKind::Project,
        }
    }

    pub fn validate_for(&self, permission: Permission) -> Result<(), PermissionScopeError> {
        match self {
            Self::Global => Ok(()),
            Self::Project(_) => match permission.target_kind() {
                Some(PermissionTargetKind::Project) => Ok(()),
                None => Err(PermissionScopeError::UntargetedPermissionInTargetScope {
                    permission,
                    target_kind: PermissionTargetKind::Project,
                }),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermissionScopeError {
    UntargetedPermissionInTargetScope {
        permission: Permission,
        target_kind: PermissionTargetKind,
    },
}

impl fmt::Display for PermissionScopeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UntargetedPermissionInTargetScope {
                permission,
                target_kind,
            } => write!(
                formatter,
                "untargeted permission '{permission}' cannot be granted in '{target_kind}' scope"
            ),
        }
    }
}

impl Error for PermissionScopeError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionLedgerEvent {
    pub permission: Permission,
    pub scope: PermissionScope,
    pub event_type: LedgerEventType,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessibleProjects {
    All,
    Specific(BTreeSet<ProjectId>),
}

impl AccessibleProjects {
    #[must_use]
    pub fn allows(&self, project_id: &ProjectId) -> bool {
        match self {
            Self::All => true,
            Self::Specific(projects) => projects.contains(project_id),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EffectiveRolePermissions {
    explicit_global: BTreeSet<Permission>,
    explicit_projects: BTreeMap<ProjectId, BTreeSet<Permission>>,
    effective_global: BTreeSet<Permission>,
    effective_projects: BTreeMap<ProjectId, BTreeSet<Permission>>,
    any_project_effective: BTreeSet<Permission>,
}

impl EffectiveRolePermissions {
    #[must_use]
    pub fn allows_untargeted(&self, permission: Permission) -> bool {
        permission.target_kind().is_none() && self.effective_global.contains(&permission)
    }

    #[must_use]
    pub fn allows_project(&self, permission: Permission, project_id: &ProjectId) -> bool {
        if permission.target_kind() != Some(PermissionTargetKind::Project) {
            return false;
        }
        self.effective_global.contains(&permission)
            || self
                .effective_projects
                .get(project_id)
                .is_some_and(|perms| perms.contains(&permission))
    }

    #[must_use]
    pub fn allows_any_project(&self, permission: Permission) -> bool {
        permission.target_kind() == Some(PermissionTargetKind::Project)
            && self.any_project_effective.contains(&permission)
    }

    #[must_use]
    pub fn allows_scope(&self, permission: Permission, scope: &PermissionScope) -> bool {
        match scope {
            PermissionScope::Global => self.effective_global.contains(&permission),
            PermissionScope::Project(project_id) => self.allows_project(permission, project_id),
        }
    }

    #[must_use]
    pub fn is_superset_of(&self, other: &Self) -> bool {
        if !other.effective_global.is_subset(&self.effective_global) {
            return false;
        }
        other.effective_projects.iter().all(|(project_id, perms)| {
            perms
                .iter()
                .all(|&perm| self.allows_project(perm, project_id))
        })
    }

    #[must_use]
    pub fn explicit_global_grants(&self) -> &BTreeSet<Permission> {
        &self.explicit_global
    }

    #[must_use]
    pub fn explicit_project_grants(&self) -> &BTreeMap<ProjectId, BTreeSet<Permission>> {
        &self.explicit_projects
    }

    #[must_use]
    pub fn effective_global_permissions(&self) -> &BTreeSet<Permission> {
        &self.effective_global
    }

    #[must_use]
    pub fn effective_project_permissions_map(&self) -> &BTreeMap<ProjectId, BTreeSet<Permission>> {
        &self.effective_projects
    }

    #[must_use]
    pub fn effective_project_permissions(&self, project_id: &ProjectId) -> BTreeSet<Permission> {
        let mut perms: BTreeSet<Permission> = self
            .effective_global
            .iter()
            .copied()
            .filter(|perm| perm.target_kind() == Some(PermissionTargetKind::Project))
            .collect();
        if let Some(scoped) = self.effective_projects.get(project_id) {
            perms.extend(scoped.iter().copied());
        }
        perms
    }

    #[must_use]
    pub fn accessible_project_ids(&self, permission: Permission) -> AccessibleProjects {
        if permission.target_kind() != Some(PermissionTargetKind::Project) {
            return AccessibleProjects::Specific(BTreeSet::new());
        }
        if self.effective_global.contains(&permission) {
            return AccessibleProjects::All;
        }
        let ids = self
            .effective_projects
            .iter()
            .filter(|(_, perms)| perms.contains(&permission))
            .map(|(project_id, _)| project_id.clone())
            .collect();
        AccessibleProjects::Specific(ids)
    }
}

pub fn fold_role_permissions(
    registry: &PermissionRegistry,
    events: impl IntoIterator<Item = PermissionLedgerEvent>,
) -> Result<EffectiveRolePermissions, PermissionScopeError> {
    let mut explicit_global: BTreeSet<Permission> = BTreeSet::new();
    let mut explicit_projects: BTreeMap<ProjectId, BTreeSet<Permission>> = BTreeMap::new();

    for event in events {
        event.scope.validate_for(event.permission)?;
        match (event.scope, event.event_type) {
            (PermissionScope::Global, LedgerEventType::Granted) => {
                explicit_global.extend([event.permission]);
            }
            (PermissionScope::Global, LedgerEventType::Revoked) => {
                explicit_global.retain(|&existing| existing != event.permission);
            }
            (PermissionScope::Project(project_id), LedgerEventType::Granted) => {
                explicit_projects
                    .entry(project_id)
                    .or_default()
                    .extend([event.permission]);
            }
            (PermissionScope::Project(project_id), LedgerEventType::Revoked) => {
                if let Some(perms) = explicit_projects.get_mut(&project_id) {
                    perms.retain(|&existing| existing != event.permission);
                }
            }
        }
    }
    explicit_projects.retain(|_, perms| !perms.is_empty());

    let mut effective_global = BTreeSet::new();
    for &perm in &explicit_global {
        effective_global.extend([perm]);
        effective_global.extend(registry.transitive_implications(perm).iter().copied());
    }

    let mut any_project_effective: BTreeSet<Permission> = effective_global
        .iter()
        .copied()
        .filter(|perm| perm.target_kind() == Some(PermissionTargetKind::Project))
        .collect();

    let mut effective_projects: BTreeMap<ProjectId, BTreeSet<Permission>> = BTreeMap::new();
    for (project_id, grants) in &explicit_projects {
        let mut scoped_effective = BTreeSet::new();
        for &perm in grants {
            scoped_effective.extend([perm]);
            scoped_effective.extend(registry.transitive_implications(perm).iter().copied());
        }
        any_project_effective.extend(scoped_effective.iter().copied());
        effective_projects
            .entry(project_id.clone())
            .or_default()
            .extend(scoped_effective);
    }

    Ok(EffectiveRolePermissions {
        explicit_global,
        explicit_projects,
        effective_global,
        effective_projects,
        any_project_effective,
    })
}
