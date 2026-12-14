// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use crate::ledger::ConversationId;
use crate::manager_catalog::CatalogHarness;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HarnessSessionId(String);

impl HarnessSessionId {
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

impl fmt::Display for HarnessSessionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for HarnessSessionId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VmId(String);

impl VmId {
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

impl fmt::Display for VmId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for VmId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TurnId(String);

impl TurnId {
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

impl fmt::Display for TurnId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for TurnId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagerSessionRecord {
    pub conversation_id: ConversationId,
    pub harness: CatalogHarness,
    pub harness_session_id: Option<HarnessSessionId>,
    pub vm_id: Option<VmId>,
    pub updated_at: i64,
}

pub trait ManagerSessionStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// # Errors
    fn get_manager_session(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<ManagerSessionRecord>, Self::Error>;

    /// # Errors
    fn upsert_manager_session(
        &self,
        conversation_id: ConversationId,
        harness: CatalogHarness,
        harness_session_id: Option<&HarnessSessionId>,
        vm_id: Option<&VmId>,
    ) -> Result<ManagerSessionRecord, Self::Error>;

    /// # Errors
    fn set_manager_session_vm(
        &self,
        conversation_id: ConversationId,
        vm_id: &VmId,
    ) -> Result<(), Self::Error>;

    /// # Errors
    fn clear_manager_session_vm(&self, conversation_id: ConversationId) -> Result<(), Self::Error>;

    /// # Errors
    fn list_active_manager_sessions(&self) -> Result<Vec<ManagerSessionRecord>, Self::Error>;
}
