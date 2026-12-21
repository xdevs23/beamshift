// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::auth::{AuthSessionGrant, SecretToken};

use super::fold::{
    EffectiveRolePermissions, LedgerEventType, PermissionLedgerEvent, PermissionLedgerKind,
    PermissionScope,
};
use super::permissions::{AccessParseError, Permission};

pub const SEEDED_OWNER_ROLE_NAME: &str = "owner";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RoleId(i64);

impl RoleId {
    pub const fn new(value: i64) -> Result<Self, AccessParseError> {
        if value <= 0 {
            return Err(AccessParseError::InvalidId {
                entity: "role",
                raw: value,
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for RoleId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl TryFrom<i64> for RoleId {
    type Error = AccessParseError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AccessLinkId(i64);

impl AccessLinkId {
    pub const fn new(value: i64) -> Result<Self, AccessParseError> {
        if value <= 0 {
            return Err(AccessParseError::InvalidId {
                entity: "access link",
                raw: value,
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for AccessLinkId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl TryFrom<i64> for AccessLinkId {
    type Error = AccessParseError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AuthSessionId(i64);

impl AuthSessionId {
    pub const fn new(value: i64) -> Result<Self, AccessParseError> {
        if value <= 0 {
            return Err(AccessParseError::InvalidId {
                entity: "auth session",
                raw: value,
            });
        }
        Ok(Self(value))
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for AuthSessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl TryFrom<i64> for AuthSessionId {
    type Error = AccessParseError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionTokenHash(String);

impl SessionTokenHash {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SessionTokenHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SessionTokenHash([REDACTED])")
    }
}

impl fmt::Display for SessionTokenHash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("[REDACTED]")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleRecord {
    pub id: RoleId,
    pub name: String,
    pub immutable: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AccessLinkStatus {
    Active,
    Used,
    Expired,
    Revoked,
}

impl AccessLinkStatus {
    #[must_use]
    pub const fn derive(
        single_use: bool,
        expires_at: Option<i64>,
        used_at: Option<i64>,
        revoked_at: Option<i64>,
        now_ms: i64,
    ) -> Self {
        if revoked_at.is_some() {
            return Self::Revoked;
        }
        if single_use && used_at.is_some() {
            return Self::Used;
        }
        if let Some(exp) = expires_at
            && exp <= now_ms
        {
            return Self::Expired;
        }
        Self::Active
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessLinkRecord {
    pub id: AccessLinkId,
    pub label: Option<String>,
    pub role_id: RoleId,
    pub role_name: String,
    pub single_use: bool,
    pub expires_at: Option<i64>,
    pub used_at: Option<i64>,
    pub revoked_at: Option<i64>,
    pub created_by_link_id: Option<AccessLinkId>,
    pub created_at: i64,
    pub active_session_count: u64,
    pub status: AccessLinkStatus,
}

impl AccessLinkRecord {
    #[must_use]
    pub const fn status_at(&self, now_ms: i64) -> AccessLinkStatus {
        AccessLinkStatus::derive(
            self.single_use,
            self.expires_at,
            self.used_at,
            self.revoked_at,
            now_ms,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateAccessLinkSpec {
    pub role_id: RoleId,
    pub label: Option<String>,
    pub single_use: bool,
    pub ttl_secs: Option<u64>,
    pub created_by_link_id: Option<AccessLinkId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeAccessLinkResult {
    pub link: AccessLinkRecord,
    pub revoked_session_ids: Vec<AuthSessionId>,
    pub revoked_session_hashes: Vec<SessionTokenHash>,
}

impl RevokeAccessLinkResult {
    #[must_use]
    pub fn revoked_session_count(&self) -> usize {
        self.revoked_session_ids.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAuthSession {
    pub session_id: AuthSessionId,
    pub link_id: AccessLinkId,
    pub link_label: Option<String>,
    pub role_id: RoleId,
    pub role_name: String,
    pub expires_at: i64,
    pub link_expires_at: Option<i64>,
}

impl ResolvedAuthSession {
    #[must_use]
    pub const fn effective_expires_at(&self) -> i64 {
        match self.link_expires_at {
            Some(link_exp) if link_exp < self.expires_at => link_exp,
            _ => self.expires_at,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpSubjectKind {
    Tab,
    Conversation,
    Schedule,
}

impl McpSubjectKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Tab => "tab",
            Self::Conversation => "conversation",
            Self::Schedule => "schedule",
        }
    }
}

impl fmt::Display for McpSubjectKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSubjectKindParseError {
    pub raw: String,
}

impl fmt::Display for McpSubjectKindParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown MCP subject kind: {}", self.raw)
    }
}

impl Error for McpSubjectKindParseError {}

impl FromStr for McpSubjectKind {
    type Err = McpSubjectKindParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "tab" => Ok(Self::Tab),
            "conversation" => Ok(Self::Conversation),
            "schedule" => Ok(Self::Schedule),
            other => Err(McpSubjectKindParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpSubjectBinding {
    pub subject_kind: McpSubjectKind,
    pub subject_id: String,
    pub role_id: RoleId,
    pub link_id: Option<AccessLinkId>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionLedgerEntry {
    pub ledger: PermissionLedgerKind,
    pub id: i64,
    pub role_id: RoleId,
    pub scope: PermissionScope,
    pub permission: Permission,
    pub event_type: LedgerEventType,
    pub actor_link_id: Option<AccessLinkId>,
    pub actor_link_label: Option<String>,
    pub created_at: i64,
}

impl PermissionLedgerEntry {
    #[must_use]
    pub fn into_event(self) -> PermissionLedgerEvent {
        PermissionLedgerEvent {
            permission: self.permission,
            scope: self.scope,
            event_type: self.event_type,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppendPermissionEventSpec {
    pub role_id: RoleId,
    pub scope: PermissionScope,
    pub permission: Permission,
    pub event_type: LedgerEventType,
    pub actor_link_id: Option<AccessLinkId>,
}

pub trait AccessStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn list_roles(&self) -> Result<Vec<RoleRecord>, Self::Error>;

    fn get_role(&self, id: RoleId) -> Result<Option<RoleRecord>, Self::Error>;

    fn get_role_by_name(&self, name: &str) -> Result<Option<RoleRecord>, Self::Error>;

    fn create_role(&self, name: &str) -> Result<RoleRecord, Self::Error>;

    fn rename_role(&self, id: RoleId, new_name: &str) -> Result<RoleRecord, Self::Error>;

    fn delete_role(&self, id: RoleId) -> Result<(), Self::Error>;

    fn append_permission_event(
        &self,
        spec: &AppendPermissionEventSpec,
    ) -> Result<PermissionLedgerEntry, Self::Error>;

    fn list_role_ledger_entries(
        &self,
        role_id: RoleId,
    ) -> Result<Vec<PermissionLedgerEntry>, Self::Error>;

    fn fold_role_permissions_uncached(
        &self,
        role_id: RoleId,
    ) -> Result<Option<EffectiveRolePermissions>, Self::Error>;

    fn create_access_link(
        &self,
        spec: &CreateAccessLinkSpec,
    ) -> Result<(AccessLinkRecord, SecretToken), Self::Error>;

    fn list_access_links(&self) -> Result<Vec<AccessLinkRecord>, Self::Error>;

    fn get_access_link(&self, id: AccessLinkId) -> Result<Option<AccessLinkRecord>, Self::Error>;

    fn update_access_link_label(
        &self,
        id: AccessLinkId,
        label: Option<&str>,
    ) -> Result<AccessLinkRecord, Self::Error>;

    fn revoke_access_link(&self, id: AccessLinkId) -> Result<RevokeAccessLinkResult, Self::Error>;

    fn redeem_access_link(
        &self,
        token: &SecretToken,
        session_ttl_secs: u64,
    ) -> Result<Option<(AuthSessionGrant, ResolvedAuthSession)>, Self::Error>;

    fn resolve_auth_session(
        &self,
        session: &SecretToken,
    ) -> Result<Option<ResolvedAuthSession>, Self::Error>;

    fn is_auth_session_active(&self, session_id: AuthSessionId) -> Result<bool, Self::Error>;

    fn is_access_link_active(&self, link_id: AccessLinkId) -> Result<bool, Self::Error>;

    fn set_mcp_subject_binding(
        &self,
        subject_kind: McpSubjectKind,
        subject_id: &str,
        role_id: RoleId,
        link_id: Option<AccessLinkId>,
    ) -> Result<(), Self::Error>;

    fn get_mcp_subject_binding(
        &self,
        subject_kind: McpSubjectKind,
        subject_id: &str,
    ) -> Result<Option<McpSubjectBinding>, Self::Error>;

    fn delete_mcp_subject_binding(
        &self,
        subject_kind: McpSubjectKind,
        subject_id: &str,
    ) -> Result<(), Self::Error>;
}
