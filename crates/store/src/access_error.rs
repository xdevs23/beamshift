// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::access::{
    AccessLinkId, AccessParseError, PermissionId, PermissionRegistryError, PermissionScopeError,
    PermissionTargetKind, RoleId,
};
use beamshift_core::namespace::NamespaceId;

#[derive(Debug)]
pub enum AccessStoreError {
    InvalidRoleName,
    DuplicateRoleName {
        name: String,
    },
    RoleNotFound {
        id: RoleId,
    },
    RoleImmutable {
        id: RoleId,
    },
    RoleInUse {
        id: RoleId,
        active_link_count: u64,
        active_session_count: u64,
    },
    AccessLinkNotFound {
        id: AccessLinkId,
    },
    InvalidTtl {
        ttl_secs: u64,
    },
    TtlOverflow {
        ttl_secs: u64,
    },
    InvalidScope(PermissionScopeError),
    Registry(PermissionRegistryError),
    PermissionConflict {
        id: PermissionId,
        existing_namespace_id: NamespaceId,
        existing_name: String,
        existing_target_kind: Option<PermissionTargetKind>,
        declared_namespace_id: NamespaceId,
        declared_name: &'static str,
        declared_target_kind: Option<PermissionTargetKind>,
    },
    MissingSeededRole {
        name: &'static str,
    },
    SeededRoleNotImmutable {
        name: &'static str,
        id: RoleId,
    },
    UnknownStoredPermissionId {
        id: PermissionId,
    },
    InvalidStoredLedgerEventType {
        source: AccessParseError,
    },
    InvalidStoredFlag {
        field: &'static str,
        raw: i64,
    },
    InvalidStoredId {
        source: AccessParseError,
    },
    InvalidStoredTargetKind {
        source: AccessParseError,
    },
    InvalidStoredCount {
        operation: &'static str,
        raw: i64,
    },
}

impl fmt::Display for AccessStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRoleName => formatter
                .write_str("role name must be non-empty without leading or trailing spaces"),
            Self::DuplicateRoleName { name } => {
                write!(formatter, "a role named '{name}' already exists")
            }
            Self::RoleNotFound { id } => write!(formatter, "role {id} not found"),
            Self::RoleImmutable { id } => {
                write!(formatter, "role {id} is immutable and cannot be modified")
            }
            Self::RoleInUse {
                id,
                active_link_count,
                active_session_count,
            } => write!(
                formatter,
                "role {id} cannot be deleted while it has {active_link_count} active access link(s) and {active_session_count} active session(s)"
            ),
            Self::AccessLinkNotFound { id } => write!(formatter, "access link {id} not found"),
            Self::InvalidTtl { ttl_secs } => {
                write!(
                    formatter,
                    "access link TTL must be positive, got {ttl_secs}s"
                )
            }
            Self::TtlOverflow { ttl_secs } => {
                write!(
                    formatter,
                    "TTL of {ttl_secs}s exceeds SQLite timestamp range"
                )
            }
            Self::InvalidScope(err) => err.fmt(formatter),
            Self::Registry(err) => err.fmt(formatter),
            Self::PermissionConflict {
                id,
                existing_namespace_id,
                existing_name,
                existing_target_kind,
                declared_namespace_id,
                declared_name,
                declared_target_kind,
            } => {
                let existing_target =
                    existing_target_kind.map_or("none", PermissionTargetKind::as_str);
                let declared_target =
                    declared_target_kind.map_or("none", PermissionTargetKind::as_str);
                write!(
                    formatter,
                    "permission {id} conflicts with stored definition (namespace {existing_namespace_id}, '{existing_name}', target {existing_target}): declared (namespace {declared_namespace_id}, '{declared_name}', target {declared_target})"
                )
            }
            Self::MissingSeededRole { name } => {
                write!(formatter, "seeded role '{name}' is missing from the store")
            }
            Self::SeededRoleNotImmutable { name, id } => {
                write!(
                    formatter,
                    "seeded role '{name}' ({id}) is not marked immutable"
                )
            }
            Self::UnknownStoredPermissionId { id } => {
                write!(formatter, "stored permission id {id} is unknown")
            }
            Self::InvalidStoredLedgerEventType { source }
            | Self::InvalidStoredId { source }
            | Self::InvalidStoredTargetKind { source } => {
                write!(formatter, "stored {source}")
            }
            Self::InvalidStoredFlag { field, raw } => {
                write!(formatter, "stored access flag '{field}' is invalid: {raw}")
            }
            Self::InvalidStoredCount { operation, raw } => {
                write!(
                    formatter,
                    "SQLite {operation} returned negative count {raw}"
                )
            }
        }
    }
}

impl Error for AccessStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidScope(source) => Some(source),
            Self::Registry(source) => Some(source),
            Self::InvalidStoredLedgerEventType { source }
            | Self::InvalidStoredId { source }
            | Self::InvalidStoredTargetKind { source } => Some(source),
            Self::InvalidRoleName
            | Self::DuplicateRoleName { .. }
            | Self::RoleNotFound { .. }
            | Self::RoleImmutable { .. }
            | Self::RoleInUse { .. }
            | Self::AccessLinkNotFound { .. }
            | Self::InvalidTtl { .. }
            | Self::TtlOverflow { .. }
            | Self::PermissionConflict { .. }
            | Self::MissingSeededRole { .. }
            | Self::SeededRoleNotImmutable { .. }
            | Self::UnknownStoredPermissionId { .. }
            | Self::InvalidStoredFlag { .. }
            | Self::InvalidStoredCount { .. } => None,
        }
    }
}

impl From<PermissionScopeError> for AccessStoreError {
    fn from(error: PermissionScopeError) -> Self {
        Self::InvalidScope(error)
    }
}

impl From<PermissionRegistryError> for AccessStoreError {
    fn from(error: PermissionRegistryError) -> Self {
        Self::Registry(error)
    }
}
