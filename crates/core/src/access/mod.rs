// SPDX-License-Identifier: AGPL-3.0-only

mod fold;
mod models;
mod permissions;
#[cfg(test)]
mod tests;

pub use fold::{
    ALL_PERMISSION_LEDGERS, AccessibleProjects, EffectiveRolePermissions, LedgerEventType,
    PermissionLedgerEvent, PermissionLedgerKind, PermissionScope, PermissionScopeError,
    fold_role_permissions,
};
pub use models::{
    AccessLinkId, AccessLinkRecord, AccessLinkStatus, AccessStore, AppendPermissionEventSpec,
    AuthSessionId, CreateAccessLinkSpec, McpSubjectBinding, McpSubjectKind,
    McpSubjectKindParseError, PermissionLedgerEntry, ResolvedAuthSession, RevokeAccessLinkResult,
    RoleId, RoleRecord, SEEDED_OWNER_ROLE_NAME, SessionTokenHash,
};
pub use permissions::{
    AccessParseError, NS_ACCESS, NS_ACCESS_LINKS, NS_ACCESS_ROLES, NS_HOST, NS_HOST_COMMANDS,
    NS_HOST_DASHBOARD, NS_HOST_FS, NS_HOST_HARNESSES, NS_HOST_NETWORK, NS_HOST_SCRATCH,
    NS_HOST_SHELL, NS_HOST_VMS, NS_PROJECT, NS_PROJECT_BOARD, NS_PROJECT_FILES, NS_PROJECT_MANAGER,
    NS_PROJECT_SHELL, NS_PROJECT_VM, NS_PROJECT_WORKTREES, NS_PROJECTS, PERMISSION_IMPLICATIONS,
    PERMISSION_NAMESPACE_DECLS, Permission, PermissionId, PermissionRegistry,
    PermissionRegistryError, PermissionSpec, PermissionTargetKind,
};
